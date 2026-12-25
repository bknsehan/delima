//! Pure annotation model, coordinate mapping, and vector PDF overlay export.
//!
//! Annotations are stored in normalized **document-display** coordinates
//! (`0.0..=1.0`, top-left origin, matching `pdftoppm` output with each page's
//! built-in `/Rotate` already applied). That keeps strokes locked to the page
//! content across zooming, resizing, and viewer rotation.
//!
//! Exporting builds a tiny pure-Rust PDF 1.4 containing only vector highlight
//! and pen paths, then overlays it onto the original PDF via `qpdf --overlay`.
//! The source PDF is never overwritten.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static EXPORT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Active pointer tool in the PDF viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolMode {
    /// Drag to select text and copy with `Ctrl+C`.
    #[default]
    Select,
    /// Semi-transparent highlighter (`stabilo`).
    Highlight,
    /// Opaque freehand pen (`pulpen`).
    Pen,
}

/// Kind of stored annotation stroke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrokeKind {
    /// Translucent multiplied highlighter stroke.
    Highlight,
    /// Solid opaque pen stroke.
    Pen,
}

/// Preset highlight colors (RGB in `0.0..=1.0`).
pub const HIGHLIGHT_COLORS: [(&str, [f64; 3]); 4] = [
    ("Yellow", [0.98, 0.80, 0.08]),
    ("Green", [0.29, 0.87, 0.50]),
    ("Pink", [0.96, 0.45, 0.71]),
    ("Blue", [0.22, 0.74, 0.97]),
];

/// Preset pen colors (RGB in `0.0..=1.0`).
pub const PEN_COLORS: [(&str, [f64; 3]); 4] = [
    ("Ink", [0.12, 0.16, 0.23]),
    ("Red", [0.86, 0.15, 0.15]),
    ("Blue", [0.15, 0.39, 0.92]),
    ("Green", [0.09, 0.64, 0.29]),
];

/// Default highlighter stroke width as a fraction of displayed page width.
pub const DEFAULT_HIGHLIGHT_WIDTH_NORM: f64 = 0.024;
/// Default pen stroke width as a fraction of displayed page width.
pub const DEFAULT_PEN_WIDTH_NORM: f64 = 0.0032;
/// Alpha used for highlighter strokes on screen and in exported PDFs.
pub const HIGHLIGHT_ALPHA: f64 = 0.35;

/// One freehand highlighter or pen stroke pinned to a page.
#[derive(Clone, Debug, PartialEq)]
pub struct AnnotationStroke {
    /// 1-based page number.
    pub page: u32,
    /// Highlighter or pen rendering mode.
    pub kind: StrokeKind,
    /// Linear RGB color components in `0.0..=1.0`.
    pub color: [f64; 3],
    /// Stroke width relative to the displayed page width.
    pub width_norm: f64,
    /// Stroke samples in document-display normalized coordinates (`0..=1`).
    pub points: Vec<(f64, f64)>,
}

/// Ordered annotation history for the currently open PDF document.
#[derive(Clone, Debug, Default)]
pub struct AnnotationStore {
    strokes: Vec<AnnotationStroke>,
}

impl AnnotationStore {
    /// Creates an empty annotation store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a completed stroke when it has at least one point.
    pub fn push(&mut self, stroke: AnnotationStroke) {
        if stroke.page == 0 || stroke.points.is_empty() {
            return;
        }
        self.strokes.push(stroke);
    }

    /// Removes and returns the most recently added stroke.
    pub fn undo(&mut self) -> Option<AnnotationStroke> {
        self.strokes.pop()
    }

    /// Removes all strokes on `page` and returns how many were removed.
    pub fn clear_page(&mut self, page: u32) -> usize {
        let before = self.strokes.len();
        self.strokes.retain(|stroke| stroke.page != page);
        before - self.strokes.len()
    }

    /// Removes every stroke across all pages.
    pub fn clear_all(&mut self) {
        self.strokes.clear();
    }

    /// Returns whether no annotations exist.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.strokes.is_empty()
    }

    /// Total number of stored strokes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.strokes.len()
    }

    /// Returns all strokes belonging to `page`, in drawing order.
    #[must_use]
    pub fn strokes_for_page(&self, page: u32) -> Vec<&AnnotationStroke> {
        self.strokes
            .iter()
            .filter(|stroke| stroke.page == page)
            .collect()
    }

    /// Counts strokes on `page`.
    #[must_use]
    pub fn count_on_page(&self, page: u32) -> usize {
        self.strokes
            .iter()
            .filter(|stroke| stroke.page == page)
            .count()
    }
}

/// Computes the extra clockwise rotation (0/90/180/270) applied by the viewer
/// relative to the PDF page's built-in `/Rotate`.
#[must_use]
pub fn relative_rotation(view_rotation_deg: u16, base_rotation_deg: i32) -> u16 {
    let view = i32::from(view_rotation_deg).rem_euclid(360);
    let base = base_rotation_deg.rem_euclid(360);
    let diff = (view - base).rem_euclid(360);
    (((diff + 45) / 90) % 4 * 90) as u16
}

/// Converts normalized screen coordinates `(sx, sy)` on a rotated page widget
/// back into normalized document-display coordinates `(dx, dy)`.
#[must_use]
pub fn screen_to_doc_norm(sx: f64, sy: f64, relative_rot_deg: u16) -> (f64, f64) {
    let sx = sx.clamp(0.0, 1.0);
    let sy = sy.clamp(0.0, 1.0);
    match relative_rot_deg % 360 {
        90 => (sy, 1.0 - sx),
        180 => (1.0 - sx, 1.0 - sy),
        270 => (1.0 - sy, sx),
        _ => (sx, sy),
    }
}

/// Converts normalized document-display coordinates `(dx, dy)` to normalized
/// screen coordinates `(sx, sy)` on a rotated page widget.
#[must_use]
pub fn doc_to_screen_norm(dx: f64, dy: f64, relative_rot_deg: u16) -> (f64, f64) {
    let dx = dx.clamp(0.0, 1.0);
    let dy = dy.clamp(0.0, 1.0);
    match relative_rot_deg % 360 {
        90 => (1.0 - dy, dx),
        180 => (1.0 - dx, 1.0 - dy),
        270 => (dy, 1.0 - dx),
        _ => (dx, dy),
    }
}

/// Maps normalized document-display coordinates `(dx, dy)` (top-left origin,
/// matching `pdftoppm`) into raw PDF user-space points (bottom-left origin,
/// unrotated `MediaBox`).
#[must_use]
pub fn doc_norm_to_pdf_pt(
    dx: f64,
    dy: f64,
    raw_width_pt: f64,
    raw_height_pt: f64,
    base_rotation_deg: i32,
) -> (f64, f64) {
    let (ux, uy) = match base_rotation_deg.rem_euclid(360) {
        // Page rotated 90° CW: displayed top-left maps to raw (0, 0) bottom-left.
        90 => (dy, dx),
        180 => (1.0 - dx, dy),
        270 => (1.0 - dy, 1.0 - dx),
        _ => (dx, 1.0 - dy),
    };
    (ux * raw_width_pt, uy * raw_height_pt)
}

/// Computes the unrotated PDF `MediaBox` width and height when `pdfinfo`
/// already swapped dimensions for a 90°/270° rotated page.
#[must_use]
pub fn displayed_to_raw_size(
    display_width_pt: f64,
    display_height_pt: f64,
    base_rotation_deg: i32,
) -> (f64, f64) {
    if base_rotation_deg.rem_euclid(360) % 180 == 90 {
        (display_height_pt, display_width_pt)
    } else {
        (display_width_pt, display_height_pt)
    }
}

/// Suggests a non-destructive export file name for an annotated copy of `input`.
#[must_use]
pub fn suggested_export_name(input: &Path) -> String {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("document");
    format!("{stem}-annotated.pdf")
}

/// Builds a pure-Rust PDF 1.4 overlay containing all strokes in `store`.
///
/// Each page in `page_sizes_pt` represents the page's **displayed** size in
/// points (matching `pdfinfo` output). When a page has no annotations, its
/// overlay page is kept blank so `qpdf --overlay` lines pages up 1:1.
#[must_use]
pub fn build_overlay_pdf(
    page_sizes_pt: &[(f64, f64)],
    page_rotations: &[i32],
    store: &AnnotationStore,
) -> Vec<u8> {
    let page_count = page_sizes_pt.len().max(1);
    let mut objects: Vec<Vec<u8>> = Vec::with_capacity(3 + page_count * 2);

    // Object 1: Catalog (filled after page ids are known).
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    // Object 2: Pages placeholder.
    objects.push(Vec::new());
    // Object 3: Shared ExtGState dictionary resource.
    objects.push(
        format!(
            "<< /ExtGState << /GS_HL << /Type /ExtGState /ca {HIGHLIGHT_ALPHA:.2} /CA {HIGHLIGHT_ALPHA:.2} /BM /Multiply >> /GS_PEN << /Type /ExtGState /ca 1.0 /CA 1.0 /BM /Normal >> >> >>"
        )
        .into_bytes(),
    );

    let mut kids = Vec::with_capacity(page_count);
    for index in 0..page_count {
        let page_num = (index + 1) as u32;
        let (disp_w, disp_h) = page_sizes_pt.get(index).copied().unwrap_or((595.28, 841.89));
        let base_rot = page_rotations.get(index).copied().unwrap_or(0);
        let (raw_w, raw_h) = displayed_to_raw_size(disp_w, disp_h, base_rot);

        let stream_data = build_page_stream(page_num, disp_w, raw_w, raw_h, base_rot, store);
        let page_obj_id = objects.len() + 1;
        let content_obj_id = page_obj_id + 1;
        kids.push(format!("{page_obj_id} 0 R"));

        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {raw_w:.3} {raw_h:.3}] /Resources 3 0 R /Contents {content_obj_id} 0 R >>"
            )
            .into_bytes(),
        );
        let mut content_obj = format!("<< /Length {} >>\nstream\n", stream_data.len()).into_bytes();
        content_obj.extend_from_slice(&stream_data);
        content_obj.extend_from_slice(b"\nendstream");
        objects.push(content_obj);
    }

    objects[1] = format!(
        "<< /Type /Pages /Kids [{}] /Count {} >>",
        kids.join(" "),
        kids.len()
    )
    .into_bytes();

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (index, obj) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
        pdf.extend_from_slice(obj);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref_offset = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}

fn build_page_stream(
    page_num: u32,
    disp_w: f64,
    raw_w: f64,
    raw_h: f64,
    base_rot: i32,
    store: &AnnotationStore,
) -> Vec<u8> {
    let strokes = store.strokes_for_page(page_num);
    if strokes.is_empty() {
        return Vec::new();
    }
    let mut out = String::new();
    for stroke in strokes {
        if stroke.points.is_empty() {
            continue;
        }
        let gs = match stroke.kind {
            StrokeKind::Highlight => "/GS_HL",
            StrokeKind::Pen => "/GS_PEN",
        };
        let width_pt = (stroke.width_norm * disp_w).max(0.5);
        let [r, g, b] = stroke.color;
        let _ = writeln!(
            out,
            "q {gs} gs {r:.3} {g:.3} {b:.3} RG {width_pt:.2} w 1 J 1 j"
        );
        let (x0, y0) = doc_norm_to_pdf_pt(
            stroke.points[0].0,
            stroke.points[0].1,
            raw_w,
            raw_h,
            base_rot,
        );
        let _ = writeln!(out, "{x0:.2} {y0:.2} m");
        if stroke.points.len() == 1 {
            // Round cap makes a zero-length segment render as a clean dot.
            let _ = writeln!(out, "{x0:.2} {y0:.2} l");
        } else {
            for &(dx, dy) in &stroke.points[1..] {
                let (x, y) = doc_norm_to_pdf_pt(dx, dy, raw_w, raw_h, base_rot);
                let _ = writeln!(out, "{x:.2} {y:.2} l");
            }
        }
        out.push_str("S Q\n");
    }
    out.into_bytes()
}

/// Checks whether `output` refers to the same file as `input`.
#[must_use]
pub fn paths_match(input: &Path, output: &Path) -> bool {
    if input == output {
        return true;
    }
    match (std::fs::canonicalize(input), std::fs::canonicalize(output)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Exports `input_pdf` with `overlay_pdf` composited on top into a **new** file
/// at `output_pdf` using `qpdf --overlay`.
///
/// Refuses to overwrite `input_pdf`. Both temporary files are always cleaned up.
pub fn export_annotated_pdf(
    qpdf: &Path,
    input_pdf: &Path,
    output_pdf: &Path,
    overlay_bytes: &[u8],
) -> Result<(), String> {
    if paths_match(input_pdf, output_pdf) {
        return Err(
            "Choose a new file name to export. Reader will not overwrite the original PDF."
                .to_string(),
        );
    }
    let parent = output_pdf
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!(
            "The export folder does not exist: {}",
            parent.display()
        ));
    }

    let nonce = EXPORT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let overlay_path = std::env::temp_dir().join(format!("delima-reader-overlay-{pid}-{nonce}.pdf"));
    let file_name = output_pdf
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("export.pdf");
    let tmp_output = parent.join(format!(".{file_name}.export-{pid}-{nonce}.pdf"));

    std::fs::write(&overlay_path, overlay_bytes)
        .map_err(|error| format!("Could not write temporary annotation overlay: {error}"))?;

    let status = Command::new(qpdf)
        .arg(input_pdf)
        .arg("--overlay")
        .arg(&overlay_path)
        .arg("--")
        .arg(&tmp_output)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .output();

    let _ = std::fs::remove_file(&overlay_path);

    let output = match status {
        Ok(output) => output,
        Err(error) => {
            let _ = std::fs::remove_file(&tmp_output);
            return Err(format!(
                "Could not run qpdf ({error}). Install qpdf to export annotated PDFs."
            ));
        }
    };
    // qpdf exits 0 on success and 3 on success-with-warnings.
    let code = output.status.code().unwrap_or(1);
    if code != 0 && code != 3 {
        let _ = std::fs::remove_file(&tmp_output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("qpdf failed with exit code {code}")
        } else {
            format!("qpdf failed: {detail}")
        });
    }
    if let Err(error) = std::fs::rename(&tmp_output, output_pdf) {
        let _ = std::fs::remove_file(&tmp_output);
        return Err(format!("Could not save exported PDF: {error}"));
    }
    let _: PathBuf = tmp_output;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annotation_store_push_undo_and_clear() {
        let mut store = AnnotationStore::new();
        assert!(store.is_empty());
        store.push(AnnotationStroke {
            page: 1,
            kind: StrokeKind::Highlight,
            color: HIGHLIGHT_COLORS[0].1,
            width_norm: DEFAULT_HIGHLIGHT_WIDTH_NORM,
            points: vec![(0.1, 0.2), (0.4, 0.2)],
        });
        store.push(AnnotationStroke {
            page: 2,
            kind: StrokeKind::Pen,
            color: PEN_COLORS[1].1,
            width_norm: DEFAULT_PEN_WIDTH_NORM,
            points: vec![(0.5, 0.5)],
        });
        // Empty strokes are ignored.
        store.push(AnnotationStroke {
            page: 1,
            kind: StrokeKind::Pen,
            color: PEN_COLORS[0].1,
            width_norm: DEFAULT_PEN_WIDTH_NORM,
            points: Vec::new(),
        });
        assert_eq!(store.len(), 2);
        assert_eq!(store.count_on_page(1), 1);
        assert_eq!(store.strokes_for_page(2).len(), 1);
        assert_eq!(store.clear_page(1), 1);
        assert_eq!(store.len(), 1);
        assert!(store.undo().is_some());
        assert!(store.is_empty());
    }

    #[test]
    fn rotation_coordinate_transforms_round_trip() {
        for rot in [0u16, 90, 180, 270] {
            let (dx, dy) = screen_to_doc_norm(0.25, 0.7, rot);
            let (sx, sy) = doc_to_screen_norm(dx, dy, rot);
            assert!((sx - 0.25).abs() < 1e-9, "rot={rot} sx={sx}");
            assert!((sy - 0.7).abs() < 1e-9, "rot={rot} sy={sy}");
        }
        assert_eq!(relative_rotation(90, 0), 90);
        assert_eq!(relative_rotation(0, 90), 270);
        assert_eq!(relative_rotation(180, 90), 90);

        let (px, py) = doc_norm_to_pdf_pt(0.0, 0.0, 612.0, 792.0, 0);
        assert!((px - 0.0).abs() < 1e-6);
        assert!((py - 792.0).abs() < 1e-6);
        let (px2, py2) = doc_norm_to_pdf_pt(0.5, 1.0, 612.0, 792.0, 0);
        assert!((px2 - 306.0).abs() < 1e-6);
        assert!((py2 - 0.0).abs() < 1e-6);
    }

    #[test]
    fn overlay_pdf_contains_expected_structure_and_strokes() {
        let mut store = AnnotationStore::new();
        store.push(AnnotationStroke {
            page: 1,
            kind: StrokeKind::Highlight,
            color: HIGHLIGHT_COLORS[0].1,
            width_norm: DEFAULT_HIGHLIGHT_WIDTH_NORM,
            points: vec![(0.1, 0.2), (0.6, 0.2)],
        });
        store.push(AnnotationStroke {
            page: 2,
            kind: StrokeKind::Pen,
            color: PEN_COLORS[1].1,
            width_norm: DEFAULT_PEN_WIDTH_NORM,
            points: vec![(0.3, 0.4), (0.35, 0.45)],
        });
        let bytes = build_overlay_pdf(&[(612.0, 792.0), (595.28, 841.89)], &[0, 0], &store);
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.starts_with("%PDF-1.4\n"));
        assert!(text.contains("/Count 2"));
        assert!(text.contains("/GS_HL gs"));
        assert!(text.contains("/GS_PEN gs"));
        assert!(text.contains("/BM /Multiply"));
        assert!(text.contains("%%EOF"));
    }

    #[test]
    fn export_refuses_to_overwrite_source_and_suggests_annotated_name() {
        let src = Path::new("/tmp/lecture-notes.pdf");
        assert_eq!(suggested_export_name(src), "lecture-notes-annotated.pdf");
        let err = export_annotated_pdf(Path::new("/usr/bin/qpdf"), src, src, b"%PDF-1.4\n")
            .unwrap_err();
        assert!(err.contains("overwrite"), "unexpected error: {err}");
    }

    #[test]
    fn qpdf_overlay_round_trip_when_installed() {
        let qpdf = Path::new("/usr/bin/qpdf");
        if !qpdf.is_file() {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "delima-reader-export-test-{}-{}",
            std::process::id(),
            EXPORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let input = dir.join("input.pdf");
        let output = dir.join("input-annotated.pdf");

        let content = b"BT /F1 18 Tf 72 720 Td (Export Test) Tj ET";
        let objs = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", content.len()).as_bytes(),
                content,
                b"\nendstream",
            ]
            .concat(),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offs = Vec::new();
        for (i, obj) in objs.iter().enumerate() {
            offs.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(obj);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xr = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for off in offs {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xr}\n%%EOF\n", objs.len() + 1)
                .as_bytes(),
        );
        std::fs::write(&input, &pdf).expect("write input");

        let mut store = AnnotationStore::new();
        store.push(AnnotationStroke {
            page: 1,
            kind: StrokeKind::Highlight,
            color: HIGHLIGHT_COLORS[0].1,
            width_norm: DEFAULT_HIGHLIGHT_WIDTH_NORM,
            points: vec![(0.1, 0.1), (0.5, 0.1)],
        });
        let overlay = build_overlay_pdf(&[(612.0, 792.0)], &[0], &store);
        export_annotated_pdf(qpdf, &input, &output, &overlay).expect("export");
        assert!(output.is_file());
        let check = Command::new(qpdf).args(["--check"]).arg(&output).output().expect("qpdf check");
        assert!(check.status.success(), "qpdf --check failed: {:?}", check);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
