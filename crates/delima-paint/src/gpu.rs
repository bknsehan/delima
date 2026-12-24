//! GPU document renderer for the paint canvas.
//!
//! One full-document RGBA8 texture holds the composited image; dirty 128×128
//! tiles are uploaded with `glTexSubImage2D`. A single textured quad is drawn
//! through a 3×3 matrix built from [`ViewTransform`], so pan, zoom, rotation
//! and mirroring cost one uniform update — no recompositing and no Cairo tile
//! blits per frame. The fragment shader composites the straight-alpha texture
//! over a procedural checkerboard in document space.
//!
//! All GL entry points come from the `delima-paint-gl` FFI crate; this module
//! is safe code.

use delima_paint_gl as gl;
use delima_paint_gl::GlId;

use crate::view::ViewTransform;

const VERTEX_SHADER: &str = r#"
layout(location = 0) in vec2 a_pos;
layout(location = 1) in vec2 a_uv;
uniform mat3 u_mvp;
out vec2 v_doc;
out vec2 v_uv;
void main() {
    v_doc = a_pos;
    v_uv = a_uv;
    vec3 p = u_mvp * vec3(a_pos, 1.0);
    gl_Position = vec4(p.xy, 0.0, 1.0);
}
"#;

const FRAGMENT_SHADER: &str = r#"
in vec2 v_doc;
in vec2 v_uv;
uniform sampler2D u_texture;
uniform vec3 u_checker_a;
uniform vec3 u_checker_b;
uniform float u_cell;
out vec4 o_color;
void main() {
    vec4 tex = texture(u_texture, v_uv);
    vec2 cell = floor(v_doc / u_cell);
    float parity = mod(cell.x + cell.y, 2.0);
    vec3 bg = mix(u_checker_a, u_checker_b, parity);
    vec3 rgb = tex.rgb * tex.a + bg * (1.0 - tex.a);
    o_color = vec4(rgb, 1.0);
}
"#;

/// Checkerboard cell size in document pixels (matches the CPU fallback).
pub const CHECKER_CELL: f32 = 12.0;

/// Background and checkerboard colors for the active theme.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasPalette {
    pub background: [f32; 3],
    pub checker_a: [f32; 3],
    pub checker_b: [f32; 3],
}

impl CanvasPalette {
    /// Dark Tupai `cr_bg` with the standard light checkerboard.
    #[must_use]
    pub fn dark() -> Self {
        Self {
            background: [0.098, 0.098, 0.110],
            checker_a: [0.93, 0.94, 0.96],
            checker_b: [0.84, 0.86, 0.90],
        }
    }

    /// Light Tupai `cr_bg` with the standard light checkerboard.
    #[must_use]
    pub fn light() -> Self {
        Self {
            background: [0.965, 0.965, 0.969],
            checker_a: [0.93, 0.94, 0.96],
            checker_b: [0.84, 0.86, 0.90],
        }
    }
}

/// Builds the column-major 3×3 matrix mapping document pixel coordinates to
/// clip space for a viewport of `width` × `height` screen pixels.
#[must_use]
pub fn mvp_matrix(view: &ViewTransform, width: f32, height: f32) -> [f32; 9] {
    let width = width.max(1.0);
    let height = height.max(1.0);
    let scale = view.scale as f32;
    let mirror = if view.mirror { -1.0 } else { 1.0 };
    let (sin_r, cos_r) = view.rotation.sin_cos();
    let (sin_r, cos_r) = (sin_r as f32, cos_r as f32);
    let dw = view.doc_w as f32;
    let dh = view.doc_h as f32;
    let ox = view.origin_x as f32;
    let oy = view.origin_y as f32;

    // Screen-space affine: sx = a*x + b*y + c, sy = d*x + e*y + f.
    let a = scale * mirror * cos_r;
    let b = -scale * sin_r;
    let c = ox + dw * 0.5 * scale * (1.0 - mirror * cos_r) + dh * 0.5 * scale * sin_r;
    let d = scale * mirror * sin_r;
    let e = scale * cos_r;
    let f = oy + dh * 0.5 * scale * (1.0 - cos_r) - dw * 0.5 * scale * mirror * sin_r;

    let sx = 2.0 / width;
    let sy = -2.0 / height;
    // Column-major: [col0, col1, col2].
    [
        a * sx,
        d * sy,
        0.0,
        b * sx,
        e * sy,
        0.0,
        c * sx - 1.0,
        f * sy + 1.0,
        1.0,
    ]
}

/// Owns the GL program, quad and document texture for the canvas.
pub struct GpuCanvas {
    program: Option<GlId>,
    vao: Option<GlId>,
    vbo: Option<GlId>,
    texture: Option<GlId>,
    u_mvp: i32,
    u_texture: i32,
    u_checker_a: i32,
    u_checker_b: i32,
    u_cell: i32,
    max_texture: i32,
    tex_w: i32,
    tex_h: i32,
    full_upload: bool,
    nearest: Option<bool>,
    initialized: bool,
}

impl Default for GpuCanvas {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuCanvas {
    #[must_use]
    pub fn new() -> Self {
        Self {
            program: None,
            vao: None,
            vbo: None,
            texture: None,
            u_mvp: -1,
            u_texture: -1,
            u_checker_a: -1,
            u_checker_b: -1,
            u_cell: -1,
            max_texture: 0,
            tex_w: 0,
            tex_h: 0,
            full_upload: true,
            nearest: None,
            initialized: false,
        }
    }

    #[must_use]
    pub fn initialized(&self) -> bool {
        self.initialized
    }

    /// Largest texture edge the current GL context supports.
    #[must_use]
    pub fn max_texture_size(&self) -> i32 {
        self.max_texture
    }

    /// Requests a full-document re-upload on the next sync.
    pub fn mark_full_upload(&mut self) {
        self.full_upload = true;
    }

    /// Returns and clears the pending full-upload request.
    pub fn take_full_upload(&mut self) -> bool {
        std::mem::replace(&mut self.full_upload, false)
    }

    /// Compiles the shaders and creates GL objects. The caller must hold a
    /// current GL context.
    pub fn init(&mut self) -> Result<(), String> {
        if self.initialized {
            return Ok(());
        }
        let header = if gl::is_desktop_gl() {
            "#version 330 core\n"
        } else {
            "#version 300 es\nprecision highp float;\n"
        };
        let vs_src = format!("{header}{VERTEX_SHADER}");
        let fs_src = format!("{header}{FRAGMENT_SHADER}");
        let vs = gl::create_shader(gl::GL_VERTEX_SHADER)?;
        gl::compile_shader(vs, &vs_src).inspect_err(|_| gl::delete_shader(vs))?;
        let fs = match gl::create_shader(gl::GL_FRAGMENT_SHADER) {
            Ok(fs) => fs,
            Err(error) => {
                gl::delete_shader(vs);
                return Err(error);
            }
        };
        if let Err(error) = gl::compile_shader(fs, &fs_src) {
            gl::delete_shader(vs);
            gl::delete_shader(fs);
            return Err(error);
        }
        let program = match gl::create_program() {
            Ok(program) => program,
            Err(error) => {
                gl::delete_shader(vs);
                gl::delete_shader(fs);
                return Err(error);
            }
        };
        gl::attach_shader(program, vs);
        gl::attach_shader(program, fs);
        gl::bind_attrib_location(program, 0, "a_pos");
        gl::bind_attrib_location(program, 1, "a_uv");
        let link = gl::link_program(program);
        gl::delete_shader(vs);
        gl::delete_shader(fs);
        if let Err(error) = link {
            gl::delete_program(program);
            return Err(error);
        }

        let vao = gl::create_vertex_array();
        let vbo = gl::create_buffer();
        gl::bind_vertex_array(vao);
        gl::bind_buffer(gl::GL_ARRAY_BUFFER, vbo);
        // 4 vertices × 4 floats (pos_x, pos_y, u, v).
        gl::buffer_data(gl::GL_ARRAY_BUFFER, 16 * 4, gl::GL_DYNAMIC_DRAW);
        gl::enable_vertex_attrib_array(0);
        gl::vertex_attrib_pointer(0, 2, 16, 0);
        gl::enable_vertex_attrib_array(1);
        gl::vertex_attrib_pointer(1, 2, 16, 8);
        gl::bind_buffer(gl::GL_ARRAY_BUFFER, GlId(0));
        gl::bind_vertex_array(GlId(0));

        let texture = gl::create_texture();
        gl::bind_texture_2d(texture.0);
        gl::texture_parameter_i32(
            gl::GL_TEXTURE_2D,
            gl::GL_TEXTURE_WRAP_S,
            gl::GL_CLAMP_TO_EDGE as i32,
        );
        gl::texture_parameter_i32(
            gl::GL_TEXTURE_2D,
            gl::GL_TEXTURE_WRAP_T,
            gl::GL_CLAMP_TO_EDGE as i32,
        );
        gl::texture_parameter_i32(
            gl::GL_TEXTURE_2D,
            gl::GL_TEXTURE_MIN_FILTER,
            gl::GL_LINEAR as i32,
        );
        gl::texture_parameter_i32(
            gl::GL_TEXTURE_2D,
            gl::GL_TEXTURE_MAG_FILTER,
            gl::GL_LINEAR as i32,
        );
        gl::bind_texture_2d(0);

        self.u_mvp = gl::uniform_location(program, "u_mvp");
        self.u_texture = gl::uniform_location(program, "u_texture");
        self.u_checker_a = gl::uniform_location(program, "u_checker_a");
        self.u_checker_b = gl::uniform_location(program, "u_checker_b");
        self.u_cell = gl::uniform_location(program, "u_cell");
        self.max_texture = gl::get_integerv(0x0D33);
        if self.max_texture <= 0 {
            self.max_texture = 4096;
        }
        self.program = Some(program);
        self.vao = Some(vao);
        self.vbo = Some(vbo);
        self.texture = Some(texture);
        self.tex_w = 0;
        self.tex_h = 0;
        self.full_upload = true;
        self.nearest = None;
        self.initialized = true;
        Ok(())
    }

    /// Releases GL objects. The caller must hold a current GL context.
    pub fn shutdown(&mut self) {
        if let Some(texture) = self.texture.take() {
            gl::delete_texture(texture);
        }
        if let Some(vbo) = self.vbo.take() {
            gl::delete_buffer(vbo);
        }
        if let Some(vao) = self.vao.take() {
            gl::delete_vertex_array(vao);
        }
        if let Some(program) = self.program.take() {
            gl::delete_program(program);
        }
        self.tex_w = 0;
        self.tex_h = 0;
        self.full_upload = true;
        self.nearest = None;
        self.initialized = false;
    }

    /// Allocates or resizes the document texture. Returns true when the
    /// texture was (re)allocated and needs a full upload.
    pub fn ensure_texture(&mut self, width: i32, height: i32) -> bool {
        if width <= 0 || height <= 0 {
            return false;
        }
        if self.tex_w == width && self.tex_h == height {
            return false;
        }
        let Some(texture) = self.texture else {
            return false;
        };
        gl::bind_texture_2d(texture.0);
        gl::pixel_store_i32(gl::GL_UNPACK_ALIGNMENT, 4);
        gl::tex_image_2d_rgba8(width, height, None);
        gl::bind_texture_2d(0);
        self.tex_w = width;
        self.tex_h = height;
        self.full_upload = true;
        true
    }

    /// Uploads one tile (row-major RGBA8, `tile_w` × `tile_h` cropped from the
    /// 128-pixel tile stride) into the document texture at `(x, y)`.
    pub fn upload_tile(
        &mut self,
        x: i32,
        y: i32,
        tile_w: i32,
        tile_h: i32,
        stride_px: i32,
        rgba: &[u8],
    ) {
        if tile_w <= 0 || tile_h <= 0 {
            return;
        }
        let Some(texture) = self.texture else {
            return;
        };
        gl::bind_texture_2d(texture.0);
        gl::pixel_store_i32(gl::GL_UNPACK_ALIGNMENT, 4);
        let row_bytes = (tile_w as usize) * 4;
        if stride_px == tile_w {
            gl::tex_sub_image_2d_rgba8(x, y, tile_w, tile_h, rgba);
        } else {
            let mut packed = vec![0u8; row_bytes * tile_h as usize];
            let stride = (stride_px as usize) * 4;
            for row in 0..tile_h as usize {
                let src = row * stride;
                let dst = row * row_bytes;
                if src + row_bytes <= rgba.len() {
                    packed[dst..dst + row_bytes].copy_from_slice(&rgba[src..src + row_bytes]);
                }
            }
            gl::tex_sub_image_2d_rgba8(x, y, tile_w, tile_h, &packed);
        }
        gl::bind_texture_2d(0);
    }

    /// Draws the document quad for the current frame.
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        viewport_w: i32,
        viewport_h: i32,
        view: &ViewTransform,
        palette: CanvasPalette,
        pixelated: bool,
    ) {
        let (Some(program), Some(vao), Some(vbo), Some(texture)) =
            (self.program, self.vao, self.vbo, self.texture)
        else {
            return;
        };
        if viewport_w <= 0 || viewport_h <= 0 || view.doc_w <= 0.0 || view.doc_h <= 0.0 {
            return;
        }
        gl::viewport(0, 0, viewport_w, viewport_h);
        gl::clear_color(
            palette.background[0],
            palette.background[1],
            palette.background[2],
            1.0,
        );
        gl::clear(gl::GL_COLOR_BUFFER_BIT);

        if self.nearest != Some(pixelated) {
            self.nearest = Some(pixelated);
            let filter = if pixelated {
                gl::GL_NEAREST
            } else {
                gl::GL_LINEAR
            } as i32;
            gl::bind_texture_2d(texture.0);
            gl::texture_parameter_i32(gl::GL_TEXTURE_2D, gl::GL_TEXTURE_MIN_FILTER, filter);
            gl::texture_parameter_i32(gl::GL_TEXTURE_2D, gl::GL_TEXTURE_MAG_FILTER, filter);
            gl::bind_texture_2d(0);
        }

        let w = view.doc_w as f32;
        let h = view.doc_h as f32;
        let vertices: [f32; 16] = [
            0.0, 0.0, 0.0, 0.0, w, 0.0, 1.0, 0.0, w, h, 1.0, 1.0, 0.0, h, 0.0, 1.0,
        ];
        gl::bind_buffer(gl::GL_ARRAY_BUFFER, vbo);
        gl::buffer_sub_data(gl::GL_ARRAY_BUFFER, 0, &vertices);
        gl::bind_buffer(gl::GL_ARRAY_BUFFER, GlId(0));

        let mvp = mvp_matrix(view, viewport_w as f32, viewport_h as f32);
        gl::use_program(program);
        gl::uniform_matrix_3fv(self.u_mvp, &mvp);
        gl::uniform_1i(self.u_texture, 0);
        gl::uniform_3f(
            self.u_checker_a,
            palette.checker_a[0],
            palette.checker_a[1],
            palette.checker_a[2],
        );
        gl::uniform_3f(
            self.u_checker_b,
            palette.checker_b[0],
            palette.checker_b[1],
            palette.checker_b[2],
        );
        gl::uniform_1f(self.u_cell, CHECKER_CELL);

        gl::active_texture(gl::GL_TEXTURE0);
        gl::bind_texture_2d(texture.0);
        gl::bind_vertex_array(vao);
        gl::draw_arrays(gl::GL_TRIANGLE_FAN, 0, 4);
        gl::bind_vertex_array(GlId(0));
        gl::bind_texture_2d(0);
        gl::use_program(GlId(0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mvp_maps_document_corners_to_clip_space() {
        let view = ViewTransform::fit(800.0, 600.0, 400.0, 200.0);
        let m = mvp_matrix(&view, 800.0, 600.0);
        let project = |x: f32, y: f32| {
            (
                m[0] * x + m[3] * y + m[6],
                m[1] * x + m[4] * y + m[7],
            )
        };
        let (x0, y0) = project(0.0, 0.0);
        let (x1, y1) = project(400.0, 200.0);
        // Top-left of the document is left/above the bottom-right corner.
        assert!(x0 < x1 && y0 > y1);
        // The document center maps to the viewport center (origin is fit).
        let (cx, cy) = project(200.0, 100.0);
        assert!(cx.abs() < 1.0e-4);
        assert!(cy.abs() < 1.0e-4);
    }

    #[test]
    fn mvp_matches_doc_to_screen_with_rotation_and_mirror() {
        let view = ViewTransform::fit(900.0, 600.0, 400.0, 200.0)
            .with_rotation(0.6)
            .with_mirror(true);
        let m = mvp_matrix(&view, 900.0, 600.0);
        let project = |x: f32, y: f32| {
            let nx = m[0] * x + m[3] * y + m[6];
            let ny = m[1] * x + m[4] * y + m[7];
            (
                f64::from((nx + 1.0) * 0.5 * 900.0),
                f64::from((1.0 - ny) * 0.5 * 600.0),
            )
        };
        for &(x, y) in &[(0.0, 0.0), (123.0, 45.0), (400.0, 200.0), (37.5, 199.0)] {
            let (sx, sy) = view.doc_to_screen(x, y);
            let (px, py) = project(x as f32, y as f32);
            assert!((sx - px).abs() < 1.0e-3, "x {sx} != {px}");
            assert!((sy - py).abs() < 1.0e-3, "y {sy} != {py}");
        }
    }

    #[test]
    fn mvp_is_identity_centered_for_rotated_zoom() {
        let view = ViewTransform::fit(900.0, 600.0, 400.0, 200.0).with_rotation(-1.1);
        let m = mvp_matrix(&view, 900.0, 600.0);
        let project = |x: f32, y: f32| {
            (
                m[0] * x + m[3] * y + m[6],
                m[1] * x + m[4] * y + m[7],
            )
        };
        let (cx, cy) = project(200.0, 100.0);
        assert!(cx.abs() < 1.0e-4);
        assert!(cy.abs() < 1.0e-4);
    }
}
