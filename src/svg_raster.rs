/// Minimal, dependency-free SVG → RGBA8 rasterizer.
///
/// This is the replacement for the old tiny-skia-backed renderer: same
/// hand-rolled recursive-descent XML parser and SVG path-data parser (no
/// external XML/SVG crates), but the rasterization backend underneath is
/// now a small supersampled scanline filler written against nothing but
/// `std` — no `tiny-skia`, no `resvg`.
///
/// Covers the same ~95% of icon SVGs as before: shapes, fills, strokes,
/// opacity, linear/radial gradients, transforms, `<use>`/`<defs>`, and group
/// nesting. Text, filters, clip-paths, masks, and patterns are still
/// intentionally out of scope — they don't appear in icon sets.
///
/// Output is intended to be rasterized once per icon and cached to a real
/// `.png` on disk (see `icon_gpu::load_or_convert_icon_bytes`), not
/// re-rasterized every frame.
use std::collections::HashMap;
use std::error::Error;

// ============================================================================
// Public entry point
// ============================================================================

/// Rasterize `svg_bytes` at the SVG's natural size, returning (rgba, w, h)
/// as straight-alpha RGBA8. Falls back to `fallback_px × fallback_px` when
/// size cannot be determined.
pub fn rasterize(svg_bytes: &[u8], fallback_px: u32) -> Result<(Vec<u8>, u32, u32), Box<dyn Error>> {
    let text = std::str::from_utf8(svg_bytes)?;
    let root = parse_xml(text).ok_or("SVG parse error")?;

    let (vb_x, vb_y, vb_w, vb_h) = parse_viewbox(&root);
    let w = attr_f32(&root, "width", vb_w).round() as u32;
    let h = attr_f32(&root, "height", vb_h).round() as u32;
    let (w, h) = (w.clamp(1, 4096), h.clamp(1, 4096));
    let (w, h) = if w == 0 || h == 0 { (fallback_px, fallback_px) } else { (w, h) };

    let sx = w as f32 / vb_w.max(1.0);
    let sy = h as f32 / vb_h.max(1.0);
    // Maps viewBox units straight to pixel coordinates:
    // pixel = ((x - vb_x) * sx, (y - vb_y) * sy)
    let root_tx = Transform { a: sx, b: 0.0, c: 0.0, d: sy, e: -vb_x * sx, f: -vb_y * sy };

    let mut canvas = Canvas::new(w, h);
    let defs = collect_defs(&root);
    let ctx = Ctx { defs: &defs, pw: w as f32, ph: h as f32 };

    render_children(&root, &ctx, &mut canvas, root_tx, &Props::default());
    Ok((canvas.data, w, h))
}

// ============================================================================
// Geometry: affine transforms
// ============================================================================

/// Row-vector affine transform: `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
#[derive(Clone, Copy, Debug)]
struct Transform { a: f32, b: f32, c: f32, d: f32, e: f32, f: f32 }

impl Transform {
    fn identity() -> Self { Self { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: 0.0, f: 0.0 } }
    fn translate(tx: f32, ty: f32) -> Self { Self { a: 1.0, b: 0.0, c: 0.0, d: 1.0, e: tx, f: ty } }
    fn scale(sx: f32, sy: f32) -> Self { Self { a: sx, b: 0.0, c: 0.0, d: sy, e: 0.0, f: 0.0 } }
    fn rotate_deg(deg: f32) -> Self {
        let r = deg.to_radians();
        let (s, c) = (r.sin(), r.cos());
        Self { a: c, b: s, c: -s, d: c, e: 0.0, f: 0.0 }
    }
    fn skew_x(tan_rad: f32) -> Self { Self { a: 1.0, b: 0.0, c: tan_rad, d: 1.0, e: 0.0, f: 0.0 } }
    fn skew_y(tan_rad: f32) -> Self { Self { a: 1.0, b: tan_rad, c: 0.0, d: 1.0, e: 0.0, f: 0.0 } }
    fn row(a: f32, b: f32, c: f32, d: f32, e: f32, f: f32) -> Self { Self { a, b, c, d, e, f } }

    fn apply(&self, x: f32, y: f32) -> (f32, f32) {
        (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f)
    }

    /// Compose so that `self.compose_inner(inner).apply(p) == self.apply(inner.apply(p))`
    /// — i.e. `inner` (an element's own `transform` attribute) is applied
    /// FIRST, then `self` (the accumulated ancestor transform) is applied
    /// after. This matches the SVG/CSS nesting rule `CTM_child = CTM_parent
    /// × M_local`: a child's local transform maps points within its own
    /// local space, and the parent's CTM then carries that up to device
    /// space — so a `translate()` inside a scaled ancestor moves by the
    /// *scaled* distance, not the raw local one.
    fn compose_inner(&self, inner: Transform) -> Transform {
        Transform {
            a: inner.a * self.a + inner.b * self.c,
            b: inner.a * self.b + inner.b * self.d,
            c: inner.c * self.a + inner.d * self.c,
            d: inner.c * self.b + inner.d * self.d,
            e: inner.e * self.a + inner.f * self.c + self.e,
            f: inner.e * self.b + inner.f * self.d + self.f,
        }
    }
}

#[cfg(test)]
mod transform_tests {
    use super::Transform;

    /// translate(1,0) nested inside scale(2,2) must move the point by 2
    /// device units, not 1 — regression guard for the composition order.
    #[test]
    fn nested_translate_is_scaled_by_ancestor() {
        let outer = Transform::scale(2.0, 2.0);
        let inner = Transform::translate(1.0, 0.0);
        let combined = outer.compose_inner(inner);
        let (x, y) = combined.apply(0.0, 0.0);
        assert!((x - 2.0).abs() < 1e-4, "x = {x}");
        assert!((y - 0.0).abs() < 1e-4, "y = {y}");
    }
}

// ============================================================================
// Geometry: paths (flattened polylines, built once in local coordinates)
// ============================================================================

#[derive(Clone, Default)]
struct Subpath { pts: Vec<(f32, f32)>, closed: bool }

#[derive(Clone, Default)]
struct Path { subpaths: Vec<Subpath> }

struct PathBuilder {
    subpaths: Vec<Subpath>,
    cur: Vec<(f32, f32)>,
    cur_closed: bool,
    start: (f32, f32),
    last: (f32, f32),
}

impl PathBuilder {
    fn new() -> Self {
        Self { subpaths: Vec::new(), cur: Vec::new(), cur_closed: false, start: (0.0, 0.0), last: (0.0, 0.0) }
    }

    fn flush(&mut self) {
        if self.cur.len() >= 2 {
            self.subpaths.push(Subpath { pts: std::mem::take(&mut self.cur), closed: self.cur_closed });
        } else {
            self.cur.clear();
        }
        self.cur_closed = false;
    }

    fn move_to(&mut self, x: f32, y: f32) {
        self.flush();
        self.cur.push((x, y));
        self.start = (x, y);
        self.last = (x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        if self.cur.is_empty() { self.cur.push(self.last); }
        self.cur.push((x, y));
        self.last = (x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        if self.cur.is_empty() { self.cur.push(self.last); }
        flatten_quad(self.last, (x1, y1), (x, y), &mut self.cur);
        self.last = (x, y);
    }
    fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        if self.cur.is_empty() { self.cur.push(self.last); }
        flatten_cubic(self.last, (x1, y1), (x2, y2), (x, y), &mut self.cur);
        self.last = (x, y);
    }
    fn close(&mut self) {
        self.cur_closed = true;
        self.last = self.start;
    }
    fn finish(mut self) -> Option<Path> {
        self.flush();
        if self.subpaths.is_empty() { None } else { Some(Path { subpaths: self.subpaths }) }
    }

    // ── convenience shape builders (mirror the old tiny-skia call sites) ──
    fn from_rect(x: f32, y: f32, w: f32, h: f32) -> Option<Path> {
        let mut pb = PathBuilder::new();
        pb.move_to(x, y);
        pb.line_to(x + w, y);
        pb.line_to(x + w, y + h);
        pb.line_to(x, y + h);
        pb.close();
        pb.finish()
    }
    fn from_circle(cx: f32, cy: f32, r: f32) -> Option<Path> { ellipse_path(cx, cy, r, r).into() }
}

fn dist((x0, y0): (f32, f32), (x1, y1): (f32, f32)) -> f32 { ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt() }

fn flatten_quad(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), out: &mut Vec<(f32, f32)>) {
    let n = ((dist(p0, p1) + dist(p1, p2)) / 3.0).ceil().clamp(4.0, 48.0) as usize;
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let u = 1.0 - t;
        let x = u * u * p0.0 + 2.0 * u * t * p1.0 + t * t * p2.0;
        let y = u * u * p0.1 + 2.0 * u * t * p1.1 + t * t * p2.1;
        out.push((x, y));
    }
}

fn flatten_cubic(p0: (f32, f32), p1: (f32, f32), p2: (f32, f32), p3: (f32, f32), out: &mut Vec<(f32, f32)>) {
    let len = dist(p0, p1) + dist(p1, p2) + dist(p2, p3);
    let n = (len / 3.0).ceil().clamp(4.0, 64.0) as usize;
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0.0 + 3.0 * u * u * t * p1.0 + 3.0 * u * t * t * p2.0 + t * t * t * p3.0;
        let y = u * u * u * p0.1 + 3.0 * u * u * t * p1.1 + 3.0 * u * t * t * p2.1 + t * t * t * p3.1;
        out.push((x, y));
    }
}

fn ellipse_path(cx: f32, cy: f32, rx: f32, ry: f32) -> Path {
    const K: f32 = 0.5522847;
    let (kx, ky) = (rx * K, ry * K);
    let mut pb = PathBuilder::new();
    pb.move_to(cx + rx, cy);
    pb.cubic_to(cx + rx, cy - ky, cx + kx, cy - ry, cx, cy - ry);
    pb.cubic_to(cx - kx, cy - ry, cx - rx, cy - ky, cx - rx, cy);
    pb.cubic_to(cx - rx, cy + ky, cx - kx, cy + ry, cx, cy + ry);
    pb.cubic_to(cx + kx, cy + ry, cx + rx, cy + ky, cx + rx, cy);
    pb.close();
    pb.finish().unwrap_or_default()
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32) -> Path {
    const K: f32 = 0.5522847;
    let (kx, ky) = (rx * K, ry * K);
    let (r, b) = (x + w, y + h);
    let mut pb = PathBuilder::new();
    pb.move_to(x + rx, y); pb.line_to(r - rx, y);
    pb.cubic_to(r - rx + kx, y, r, y + ry - ky, r, y + ry); pb.line_to(r, b - ry);
    pb.cubic_to(r, b - ry + ky, r - rx + kx, b, r - rx, b); pb.line_to(x + rx, b);
    pb.cubic_to(x + rx - kx, b, x, b - ry + ky, x, b - ry); pb.line_to(x, y + ry);
    pb.cubic_to(x, y + ry - ky, x + rx - kx, y, x + rx, y); pb.close();
    pb.finish().unwrap_or_default()
}

// ============================================================================
// Rasterizer: supersampled scanline fill over a straight-alpha RGBA8 canvas
// ============================================================================

struct Canvas { w: u32, h: u32, data: Vec<u8> }

impl Canvas {
    fn new(w: u32, h: u32) -> Self { Self { w, h, data: vec![0u8; (w as usize) * (h as usize) * 4] } }

    /// Straight-alpha "over" compositing of one coverage-weighted sample.
    fn blend(&mut self, x: i32, y: i32, r: f32, g: f32, b: f32, sa: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || sa <= 0.0 { return; }
        let idx = ((y as u32 * self.w + x as u32) * 4) as usize;
        let da = self.data[idx + 3] as f32 / 255.0;
        let dr = self.data[idx] as f32 / 255.0;
        let dg = self.data[idx + 1] as f32 / 255.0;
        let db = self.data[idx + 2] as f32 / 255.0;
        let sa = sa.min(1.0);
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 1e-4 {
            self.data[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
            return;
        }
        let out_r = (r * sa + dr * da * (1.0 - sa)) / out_a;
        let out_g = (g * sa + dg * da * (1.0 - sa)) / out_a;
        let out_b = (b * sa + db * da * (1.0 - sa)) / out_a;
        self.data[idx]     = (out_r * 255.0).round().clamp(0.0, 255.0) as u8;
        self.data[idx + 1] = (out_g * 255.0).round().clamp(0.0, 255.0) as u8;
        self.data[idx + 2] = (out_b * 255.0).round().clamp(0.0, 255.0) as u8;
        self.data[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

/// Sub-pixel supersampling grid: SS×SS samples per pixel for antialiasing.
/// 4×4 (16 samples) is a fine quality/speed tradeoff for icon-sized,
/// cached-once rasterization.
const SS: i32 = 4;

type Edge = [(f32, f32); 2];

/// Flatten every subpath of `path` through `tx` into a closed edge list
/// (fill treats open subpaths as implicitly closed) plus its device-space
/// bounding box.
fn transformed_edges(path: &Path, tx: &Transform) -> (Vec<Edge>, (f32, f32, f32, f32)) {
    let mut edges = Vec::new();
    let (mut minx, mut miny, mut maxx, mut maxy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for sp in &path.subpaths {
        if sp.pts.len() < 2 { continue; }
        let pts: Vec<(f32, f32)> = sp.pts.iter().map(|&(x, y)| tx.apply(x, y)).collect();
        for &(x, y) in &pts {
            minx = minx.min(x); maxx = maxx.max(x);
            miny = miny.min(y); maxy = maxy.max(y);
        }
        for w in pts.windows(2) { edges.push([w[0], w[1]]); }
        let (first, last) = (pts[0], *pts.last().unwrap());
        if dist(first, last) > 1e-6 { edges.push([last, first]); }
    }
    (edges, (minx, miny, maxx, maxy))
}

/// Point-in-polygon test via crossing/winding number against every edge.
/// O(edges) per sample — fine at icon resolution with a one-shot cache.
fn point_inside(edges: &[Edge], px: f32, py: f32, evenodd: bool) -> bool {
    let mut w = 0i32;
    for &[(x0, y0), (x1, y1)] in edges {
        if (y0 <= py) != (y1 <= py) {
            let t = (py - y0) / (y1 - y0);
            let xi = x0 + t * (x1 - x0);
            if xi > px {
                if evenodd { w += 1; } else { w += if y1 > y0 { 1 } else { -1 }; }
            }
        }
    }
    if evenodd { w % 2 != 0 } else { w != 0 }
}

enum PaintSrc {
    Solid([f32; 4]),
    Linear { p0: (f32, f32), p1: (f32, f32), stops: Vec<(f32, [f32; 4])> },
    Radial { c: (f32, f32), r: f32, stops: Vec<(f32, [f32; 4])> },
}

fn sample_stops(stops: &[(f32, [f32; 4])], t: f32) -> [f32; 4] {
    let t = t.clamp(0.0, 1.0);
    if stops.is_empty() { return [0.0, 0.0, 0.0, 0.0]; }
    if t <= stops[0].0 { return stops[0].1; }
    if t >= stops[stops.len() - 1].0 { return stops[stops.len() - 1].1; }
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t >= t0 && t <= t1 {
            let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0.0 };
            return [
                c0[0] + (c1[0] - c0[0]) * f,
                c0[1] + (c1[1] - c0[1]) * f,
                c0[2] + (c1[2] - c0[2]) * f,
                c0[3] + (c1[3] - c0[3]) * f,
            ];
        }
    }
    stops[stops.len() - 1].1
}

impl PaintSrc {
    fn color_at(&self, x: f32, y: f32) -> [f32; 4] {
        match self {
            PaintSrc::Solid(c) => *c,
            PaintSrc::Linear { p0, p1, stops } => {
                let (dx, dy) = (p1.0 - p0.0, p1.1 - p0.1);
                let len2 = dx * dx + dy * dy;
                let t = if len2 > 1e-6 { ((x - p0.0) * dx + (y - p0.1) * dy) / len2 } else { 0.0 };
                sample_stops(stops, t)
            }
            PaintSrc::Radial { c, r, stops } => {
                let d = dist((x, y), *c);
                let t = if *r > 1e-6 { d / r } else { 0.0 };
                sample_stops(stops, t)
            }
        }
    }
}

fn fill_path(canvas: &mut Canvas, path: &Path, tx: &Transform, evenodd: bool, paint: &PaintSrc, global_alpha: f32) {
    if global_alpha <= 0.0 { return; }
    let (edges, (minx, miny, maxx, maxy)) = transformed_edges(path, tx);
    if edges.is_empty() || !minx.is_finite() { return; }

    let x0 = (minx.floor().max(0.0)) as i32;
    let y0 = (miny.floor().max(0.0)) as i32;
    let x1 = (maxx.ceil() as i32).min(canvas.w as i32);
    let y1 = (maxy.ceil() as i32).min(canvas.h as i32);

    for py in y0..y1 {
        for px in x0..x1 {
            let mut hits = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let sample_x = px as f32 + (sx as f32 + 0.5) / SS as f32;
                    let sample_y = py as f32 + (sy as f32 + 0.5) / SS as f32;
                    if point_inside(&edges, sample_x, sample_y, evenodd) { hits += 1; }
                }
            }
            if hits == 0 { continue; }
            let coverage = hits as f32 / (SS * SS) as f32;
            let [r, g, b, a] = paint.color_at(px as f32 + 0.5, py as f32 + 0.5);
            canvas.blend(px, py, r, g, b, a * coverage * global_alpha);
        }
    }
}

/// Approximate stroking: expand each flattened segment into a quad offset
/// by half the stroke width, plus a small regular polygon ("round join/cap")
/// at every vertex — all filled together with the nonzero rule so overlaps
/// don't create gaps. Joins and caps are always rounded; icons at the sizes
/// this renders don't need miter-accurate joins.
fn stroke_to_fill(path: &Path, width: f32) -> Path {
    let hw = (width / 2.0).max(0.05);
    let mut subpaths = Vec::new();

    for sp in &path.subpaths {
        let mut pts = sp.pts.clone();
        if sp.closed && pts.first() != pts.last() {
            if let Some(&first) = pts.first() { pts.push(first); }
        }
        for w in pts.windows(2) {
            let (p0, p1) = (w[0], w[1]);
            let (dx, dy) = (p1.0 - p0.0, p1.1 - p0.1);
            let len = (dx * dx + dy * dy).sqrt();
            if len < 1e-6 { continue; }
            let (nx, ny) = (-dy / len * hw, dx / len * hw);
            subpaths.push(Subpath {
                pts: vec![
                    (p0.0 + nx, p0.1 + ny), (p1.0 + nx, p1.1 + ny),
                    (p1.0 - nx, p1.1 - ny), (p0.0 - nx, p0.1 - ny),
                ],
                closed: true,
            });
        }
        for &(cx, cy) in &pts {
            const N: usize = 10;
            let poly: Vec<(f32, f32)> = (0..N).map(|i| {
                let a = i as f32 / N as f32 * std::f32::consts::TAU;
                (cx + hw * a.cos(), cy + hw * a.sin())
            }).collect();
            subpaths.push(Subpath { pts: poly, closed: true });
        }
    }
    Path { subpaths }
}

// ============================================================================
// SVG XML tree + parser (unchanged approach: hand-rolled, zero dependencies)
// ============================================================================

struct El { name: String, attrs: Vec<(String, String)>, children: Vec<El> }

impl El {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
    fn attr2(&self, a: &str, b: &str) -> Option<&str> { self.attr(a).or_else(|| self.attr(b)) }
}

fn parse_xml(src: &str) -> Option<El> {
    let bytes = src.as_bytes();
    let mut pos = 0;
    loop {
        skip_whitespace(bytes, &mut pos);
        if pos >= bytes.len() { return None; }
        if bytes[pos] != b'<' { pos += 1; continue; }
        pos += 1;
        if pos >= bytes.len() { return None; }
        match bytes[pos] {
            b'?' => { skip_to(bytes, &mut pos, b'>'); continue; }
            b'!' => { skip_to(bytes, &mut pos, b'>'); continue; }
            b'/' => return None,
            _ => { pos -= 1; return parse_element(bytes, &mut pos); }
        }
    }
}

fn parse_element(bytes: &[u8], pos: &mut usize) -> Option<El> {
    if bytes.get(*pos) != Some(&b'<') { return None; }
    *pos += 1;

    let name = local_name(read_name(bytes, pos));
    skip_whitespace(bytes, pos);

    let mut attrs: Vec<(String, String)> = Vec::new();
    loop {
        skip_whitespace(bytes, pos);
        match bytes.get(*pos) {
            None | Some(&b'>') => { *pos += 1; break; }
            Some(&b'/') => {
                while *pos < bytes.len() && bytes[*pos] != b'>' { *pos += 1; }
                *pos += 1;
                return Some(El { name, attrs, children: Vec::new() });
            }
            _ => {
                let key = local_name(read_name(bytes, pos));
                skip_whitespace(bytes, pos);
                if bytes.get(*pos) == Some(&b'=') {
                    *pos += 1;
                    skip_whitespace(bytes, pos);
                    let val = read_attr_value(bytes, pos);
                    if !key.is_empty() { attrs.push((key, val)); }
                } else if !key.is_empty() {
                    attrs.push((key, String::new()));
                }
            }
        }
    }

    let mut children: Vec<El> = Vec::new();
    loop {
        skip_whitespace(bytes, pos);
        if *pos >= bytes.len() { break; }
        if bytes[*pos] != b'<' { skip_to(bytes, pos, b'<'); continue; }
        *pos += 1;
        if *pos >= bytes.len() { break; }
        match bytes[*pos] {
            b'/' => { skip_to(bytes, pos, b'>'); *pos += 1; break; }
            b'!' | b'?' => { skip_to(bytes, pos, b'>'); }
            _ => {
                *pos -= 1;
                if let Some(child) = parse_element(bytes, pos) { children.push(child); }
            }
        }
    }
    Some(El { name, attrs, children })
}

fn read_name<'a>(bytes: &'a [u8], pos: &mut usize) -> &'a str {
    let start = *pos;
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b':' { *pos += 1; } else { break; }
    }
    std::str::from_utf8(&bytes[start..*pos]).unwrap_or("")
}

fn read_attr_value(bytes: &[u8], pos: &mut usize) -> String {
    let quote = match bytes.get(*pos) { Some(&b'"') | Some(&b'\'') => bytes[*pos], _ => b'"' };
    *pos += 1;
    let mut out = String::new();
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if b == quote { *pos += 1; break; }
        if b == b'&' {
            *pos += 1;
            let start = *pos;
            while *pos < bytes.len() && bytes[*pos] != b';' { *pos += 1; }
            let ent = std::str::from_utf8(&bytes[start..*pos]).unwrap_or("");
            out.push_str(match ent { "amp" => "&", "lt" => "<", "gt" => ">", "quot" => "\"", "apos" => "'", _ => "" });
            *pos += 1;
        } else {
            out.push(b as char);
            *pos += 1;
        }
    }
    out
}

fn skip_whitespace(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && matches!(bytes[*pos], b' ' | b'\t' | b'\n' | b'\r') { *pos += 1; }
}
fn skip_to(bytes: &[u8], pos: &mut usize, target: u8) {
    while *pos < bytes.len() && bytes[*pos] != target { *pos += 1; }
}
fn local_name(s: &str) -> String { s.rsplit(':').next().unwrap_or(s).to_string() }

// ── defs ─────────────────────────────────────────────────────────────────

struct Defs<'a> { gradients: HashMap<&'a str, &'a El>, symbols: HashMap<&'a str, &'a El>, elements: HashMap<&'a str, &'a El> }

fn collect_defs(root: &El) -> Defs<'_> {
    let mut d = Defs { gradients: HashMap::new(), symbols: HashMap::new(), elements: HashMap::new() };
    collect_defs_rec(root, &mut d);
    d
}
fn collect_defs_rec<'a>(el: &'a El, d: &mut Defs<'a>) {
    for child in &el.children {
        if let Some(id) = child.attr("id") {
            match child.name.as_str() {
                "linearGradient" | "radialGradient" => { d.gradients.insert(id, child); }
                "symbol" => { d.symbols.insert(id, child); }
                _ => { d.elements.insert(id, child); }
            }
        }
        collect_defs_rec(child, d);
    }
}

// ── render context + props ──────────────────────────────────────────────

struct Ctx<'a> { defs: &'a Defs<'a>, pw: f32, ph: f32 }

#[derive(Clone)]
struct Props { fill: SvgPaint, fill_opacity: f32, fill_rule_evenodd: bool, stroke: SvgPaint, stroke_opacity: f32, stroke_width: f32, opacity: f32 }

impl Default for Props {
    fn default() -> Self {
        Props { fill: SvgPaint::Color(0, 0, 0), fill_opacity: 1.0, fill_rule_evenodd: false,
                stroke: SvgPaint::None, stroke_opacity: 1.0, stroke_width: 1.0, opacity: 1.0 }
    }
}

#[derive(Clone)]
enum SvgPaint { None, Color(u8, u8, u8), Url(String) }

// ── tree walk ────────────────────────────────────────────────────────────

fn render_children(parent: &El, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    for child in &parent.children { render_node(child, ctx, cv, tx, props); }
}

fn render_node(el: &El, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    if is_hidden(el) { return; }
    if el.name == "use" { render_use(el, ctx, cv, tx, props); return; }

    let ltx = el.attr("transform").and_then(parse_transform).map(|t| tx.compose_inner(t)).unwrap_or(tx);
    let lprops = inherit_props(props, el);

    match el.name.as_str() {
        "g" | "svg" | "symbol" => render_children(el, ctx, cv, ltx, &lprops),
        "path" => { if let Some(p) = el.attr("d").and_then(parse_path_d) { paint(&p, ctx, cv, ltx, &lprops); } }
        "rect" => render_rect(el, ctx, cv, ltx, &lprops),
        "circle" => render_circle(el, ctx, cv, ltx, &lprops),
        "ellipse" => render_ellipse(el, ctx, cv, ltx, &lprops),
        "line" => render_line(el, ctx, cv, ltx, &lprops),
        "polyline" => render_poly(el, false, ctx, cv, ltx, &lprops),
        "polygon" => render_poly(el, true, ctx, cv, ltx, &lprops),
        "defs" | "title" | "desc" | "metadata" | "style" => {}
        _ => render_children(el, ctx, cv, ltx, &lprops),
    }
}

fn render_use(el: &El, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    let href = el.attr2("href", "xlink:href").unwrap_or("").trim_start_matches('#');
    if href.is_empty() { return; }
    let dx = parse_f32(el.attr("x").unwrap_or("0"));
    let dy = parse_f32(el.attr("y").unwrap_or("0"));
    let ltx = tx.compose_inner(Transform::translate(dx, dy));
    let lp = inherit_props(props, el);
    if let Some(t) = ctx.defs.symbols.get(href) { render_children(t, ctx, cv, ltx, &lp); }
    else if let Some(t) = ctx.defs.elements.get(href) { render_node(t, ctx, cv, ltx, &lp); }
}

// ── shapes ───────────────────────────────────────────────────────────────

fn render_rect(el: &El, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    let (x, y) = (af(el, "x"), af(el, "y"));
    let (w, h) = (af(el, "width"), af(el, "height"));
    if w <= 0.0 || h <= 0.0 { return; }
    let rx = el.attr2("rx", "ry").map(parse_f32).unwrap_or(0.0).min(w / 2.0);
    let ry = el.attr2("ry", "rx").map(parse_f32).unwrap_or(0.0).min(h / 2.0);
    let path = if rx <= 0.0 && ry <= 0.0 { PathBuilder::from_rect(x, y, w, h) } else { Some(rounded_rect(x, y, w, h, rx, ry)) };
    if let Some(p) = path { paint(&p, ctx, cv, tx, props); }
}
fn render_circle(el: &El, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    let r = af(el, "r"); if r <= 0.0 { return; }
    if let Some(p) = PathBuilder::from_circle(af(el, "cx"), af(el, "cy"), r) { paint(&p, ctx, cv, tx, props); }
}
fn render_ellipse(el: &El, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    let (rx, ry) = (af(el, "rx"), af(el, "ry")); if rx <= 0.0 || ry <= 0.0 { return; }
    paint(&ellipse_path(af(el, "cx"), af(el, "cy"), rx, ry), ctx, cv, tx, props);
}
fn render_line(el: &El, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    let mut pb = PathBuilder::new();
    pb.move_to(af(el, "x1"), af(el, "y1"));
    pb.line_to(af(el, "x2"), af(el, "y2"));
    if let Some(p) = pb.finish() { paint(&p, ctx, cv, tx, props); }
}
fn render_poly(el: &El, close: bool, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    let pts: Vec<f32> = el.attr("points").unwrap_or("").split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
    if pts.len() < 4 { return; }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0], pts[1]);
    for ch in pts.chunks_exact(2).skip(1) { pb.line_to(ch[0], ch[1]); }
    if close { pb.close(); }
    if let Some(p) = pb.finish() { paint(&p, ctx, cv, tx, props); }
}

// ── painting ─────────────────────────────────────────────────────────────

fn paint(path: &Path, ctx: &Ctx, cv: &mut Canvas, tx: Transform, props: &Props) {
    if !matches!(props.fill, SvgPaint::None) {
        let a = props.fill_opacity * props.opacity;
        if a > 0.0 { if let Some(p) = mk_paint(&props.fill, ctx, &tx) { fill_path(cv, path, &tx, props.fill_rule_evenodd, &p, a); } }
    }
    if !matches!(props.stroke, SvgPaint::None) && props.stroke_width > 0.0 {
        let a = props.stroke_opacity * props.opacity;
        if a > 0.0 {
            if let Some(p) = mk_paint(&props.stroke, ctx, &tx) {
                let outline = stroke_to_fill(path, props.stroke_width);
                fill_path(cv, &outline, &tx, false, &p, a);
            }
        }
    }
}

fn mk_paint(sp: &SvgPaint, ctx: &Ctx, tx: &Transform) -> Option<PaintSrc> {
    match sp {
        SvgPaint::None => None,
        SvgPaint::Color(r, g, b) => Some(PaintSrc::Solid([*r as f32 / 255.0, *g as f32 / 255.0, *b as f32 / 255.0, 1.0])),
        SvgPaint::Url(id) => resolve_gradient(id, ctx, tx),
    }
}

// ── gradients ────────────────────────────────────────────────────────────

fn resolve_gradient(id: &str, ctx: &Ctx, tx: &Transform) -> Option<PaintSrc> {
    let node = ctx.defs.gradients.get(id)?;
    let base = node.attr2("href", "xlink:href").map(|h| h.trim_start_matches('#'))
        .and_then(|hid| ctx.defs.gradients.get(hid).copied()).unwrap_or(node);

    let stops = collect_stops(base);
    if stops.is_empty() { return None; }

    // Gradient control points are defined in the same user-space as the
    // shape they paint, so they're carried through the same accumulated
    // transform as the path itself.
    match node.name.as_str() {
        "linearGradient" => {
            let (x1, y1) = (gl(node, "x1", 0.0, ctx.pw), gl(node, "y1", 0.0, ctx.ph));
            let (x2, y2) = (gl(node, "x2", 1.0, ctx.pw), gl(node, "y2", 0.0, ctx.ph));
            Some(PaintSrc::Linear { p0: tx.apply(x1, y1), p1: tx.apply(x2, y2), stops })
        }
        "radialGradient" => {
            let dim = ctx.pw.max(ctx.ph);
            let (cx, cy) = (gl(node, "cx", 0.5, ctx.pw), gl(node, "cy", 0.5, ctx.ph));
            let r = gl(node, "r", 0.5, dim);
            // Focal-point offset (fx,fy) is not modeled — approximated as a
            // simple centered radial gradient, which covers the vast
            // majority of icon usage (fx≈cx, fy≈cy in practice).
            let (cx_d, cy_d) = tx.apply(cx, cy);
            let (rx_d, _) = tx.apply(cx + r, cy);
            let r_d = dist((cx_d, cy_d), (rx_d, cy_d)).max(0.001);
            Some(PaintSrc::Radial { c: (cx_d, cy_d), r: r_d, stops })
        }
        _ => None,
    }
}

fn gl(el: &El, attr: &str, default_frac: f32, dim: f32) -> f32 {
    match el.attr(attr) {
        None => default_frac * dim,
        Some(s) if s.ends_with('%') => s.trim_end_matches('%').parse::<f32>().unwrap_or(default_frac * 100.0) / 100.0 * dim,
        Some(s) => s.parse::<f32>().unwrap_or(default_frac * dim),
    }
}

fn collect_stops(el: &El) -> Vec<(f32, [f32; 4])> {
    let mut tagged: Vec<(f32, [f32; 4])> = el.children.iter().filter(|n| n.name == "stop").map(|s| {
        let offset = parse_stop_offset(s.attr("offset").unwrap_or("0"));
        let (r, g, b, a) = stop_color(s);
        (offset, [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a as f32 / 255.0])
    }).collect();
    tagged.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    tagged
}
fn parse_stop_offset(s: &str) -> f32 {
    (if s.ends_with('%') { s.trim_end_matches('%').parse::<f32>().unwrap_or(0.0) / 100.0 } else { s.parse::<f32>().unwrap_or(0.0) }).clamp(0.0, 1.0)
}
fn stop_color(stop: &El) -> (u8, u8, u8, u8) {
    let style = stop.attr("style").unwrap_or("");
    let color_src = style_prop(style, "stop-color").or_else(|| stop.attr("stop-color")).unwrap_or("black");
    let op_src = style_prop(style, "stop-opacity").or_else(|| stop.attr("stop-opacity")).unwrap_or("1");
    let (r, g, b) = parse_color(color_src).unwrap_or((0, 0, 0));
    let alpha = (op_src.parse::<f32>().unwrap_or(1.0).clamp(0.0, 1.0) * 255.0).round() as u8;
    (r, g, b, alpha)
}

// ── props inheritance ───────────────────────────────────────────────────

fn inherit_props(parent: &Props, el: &El) -> Props {
    let s = el.attr("style").unwrap_or("");
    let mut p = parent.clone();
    macro_rules! get { ($css:expr, $attr:expr) => { style_prop(s, $css).or_else(|| el.attr($attr)) } }

    if let Some(v) = get!("fill", "fill") { p.fill = parse_paint(v); }
    if let Some(v) = get!("fill-opacity", "fill-opacity") { p.fill_opacity = v.parse::<f32>().unwrap_or(p.fill_opacity).clamp(0.0, 1.0); }
    if let Some(v) = get!("fill-rule", "fill-rule") { p.fill_rule_evenodd = v == "evenodd"; }
    if let Some(v) = get!("stroke", "stroke") { p.stroke = parse_paint(v); }
    if let Some(v) = get!("stroke-opacity", "stroke-opacity") { p.stroke_opacity = v.parse::<f32>().unwrap_or(p.stroke_opacity).clamp(0.0, 1.0); }
    if let Some(v) = get!("stroke-width", "stroke-width") { p.stroke_width = v.trim_end_matches("px").parse::<f32>().unwrap_or(p.stroke_width).max(0.0); }
    if let Some(v) = get!("opacity", "opacity") { p.opacity = parent.opacity * v.parse::<f32>().unwrap_or(1.0).clamp(0.0, 1.0); }
    p
}

fn parse_paint(s: &str) -> SvgPaint {
    let s = s.trim();
    if s == "none" { return SvgPaint::None; }
    if s == "currentColor" { return SvgPaint::Color(0, 0, 0); }
    if let Some(id) = s.strip_prefix("url(#").and_then(|t| t.strip_suffix(')')) { return SvgPaint::Url(id.to_string()); }
    parse_color(s).map(|(r, g, b)| SvgPaint::Color(r, g, b)).unwrap_or(SvgPaint::None)
}
fn style_prop<'a>(style: &'a str, prop: &str) -> Option<&'a str> {
    style.split(';').find_map(|d| { let (k, v) = d.split_once(':')?; (k.trim() == prop).then(|| v.trim()) })
}

// ── color parsing ────────────────────────────────────────────────────────

fn parse_color(s: &str) -> Option<(u8, u8, u8)> {
    let s = s.trim();
    if let Some(h) = s.strip_prefix('#') { return parse_hex(h); }
    if let Some(b) = s.strip_prefix("rgb(").and_then(|t| t.strip_suffix(')')) { return parse_rgb(b); }
    if let Some(b) = s.strip_prefix("rgba(").and_then(|t| t.strip_suffix(')')) { return parse_rgb(b); }
    named(s)
}
fn parse_hex(h: &str) -> Option<(u8, u8, u8)> {
    let x = |s: &str| u8::from_str_radix(s, 16).ok();
    match h.len() {
        3 | 4 => Some((x(&h[0..1])? * 17, x(&h[1..2])? * 17, x(&h[2..3])? * 17)),
        6 | 8 => Some((x(&h[0..2])?, x(&h[2..4])?, x(&h[4..6])?)),
        _ => None,
    }
}
fn parse_rgb(b: &str) -> Option<(u8, u8, u8)> {
    let ch = |s: &str| -> Option<u8> {
        let s = s.trim();
        if s.ends_with('%') { Some((s.trim_end_matches('%').parse::<f32>().ok()? / 100.0 * 255.0).round() as u8) }
        else { Some(s.parse::<f32>().ok()?.round().clamp(0.0, 255.0) as u8) }
    };
    let v: Vec<&str> = b.split(',').collect();
    if v.len() < 3 { return None; }
    Some((ch(v[0])?, ch(v[1])?, ch(v[2])?))
}
fn named(s: &str) -> Option<(u8, u8, u8)> {
    Some(match s {
        "black" => (0, 0, 0), "white" => (255, 255, 255), "red" => (255, 0, 0), "green" => (0, 128, 0),
        "blue" => (0, 0, 255), "yellow" => (255, 255, 0), "orange" => (255, 165, 0), "purple" => (128, 0, 128),
        "pink" => (255, 192, 203), "gray" | "grey" => (128, 128, 128), "darkgray" | "darkgrey" => (169, 169, 169),
        "lightgray" | "lightgrey" => (211, 211, 211), "silver" => (192, 192, 192),
        "cyan" | "aqua" => (0, 255, 255), "magenta" | "fuchsia" => (255, 0, 255),
        "lime" => (0, 255, 0), "maroon" => (128, 0, 0), "navy" => (0, 0, 128),
        "olive" => (128, 128, 0), "teal" => (0, 128, 128), "transparent" => (0, 0, 0),
        _ => return None,
    })
}

// ── transform-attribute parsing ─────────────────────────────────────────

/// Parses a `transform="op(...) op(...) ..."` list. Per the SVG/CSS
/// composition rule, the leftmost-written operation ends up outermost
/// (applied last) and the rightmost ends up innermost (applied first) —
/// built here by starting with the first op and folding each subsequent
/// one in as `result.compose_inner(next)`.
fn parse_transform(s: &str) -> Option<Transform> {
    let mut result: Option<Transform> = None;
    let mut rest = s.trim();
    while !rest.is_empty() {
        rest = rest.trim_start();
        let p = rest.find('(')?;
        let name = rest[..p].trim();
        let after = &rest[p + 1..];
        let q = after.find(')')?;
        let args: Vec<f32> = after[..q].split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
        rest = after[q + 1..].trim_start_matches(',').trim_start();

        let t = match name {
            "translate" => Transform::translate(*args.first().unwrap_or(&0.0), *args.get(1).unwrap_or(&0.0)),
            "scale" => Transform::scale(*args.first().unwrap_or(&1.0), *args.get(1).unwrap_or(args.first().unwrap_or(&1.0))),
            "rotate" => {
                let (deg, cx, cy) = (args.first().copied().unwrap_or(0.0), args.get(1).copied().unwrap_or(0.0), args.get(2).copied().unwrap_or(0.0));
                if cx != 0.0 || cy != 0.0 {
                    Transform::translate(cx, cy).compose_inner(Transform::rotate_deg(deg)).compose_inner(Transform::translate(-cx, -cy))
                } else {
                    Transform::rotate_deg(deg)
                }
            }
            "skewX" => Transform::skew_x(args.first().copied().unwrap_or(0.0).to_radians().tan()),
            "skewY" => Transform::skew_y(args.first().copied().unwrap_or(0.0).to_radians().tan()),
            "matrix" if args.len() >= 6 => Transform::row(args[0], args[1], args[2], args[3], args[4], args[5]),
            _ => Transform::identity(),
        };
        result = Some(match result { None => t, Some(r) => r.compose_inner(t) });
    }
    result
}

// ── path data (`d`) parsing ──────────────────────────────────────────────

fn parse_path_d(d: &str) -> Option<Path> {
    let toks = tokenize_path(d);
    let mut pb = PathBuilder::new();
    let mut i = 0usize;
    let mut cx = 0.0f32; let mut cy = 0.0f32;
    let mut sx = 0.0f32; let mut sy = 0.0f32;
    let mut qx = 0.0f32; let mut qy = 0.0f32;
    let mut ox = 0.0f32; let mut oy = 0.0f32;
    let mut cmd = 'M';

    macro_rules! nf { () => {{ let v = toks.get(i).and_then(|t| t.parse::<f32>().ok()).unwrap_or(0.0); i += 1; v }} }

    while i < toks.len() {
        if let Some(tok) = toks.get(i) {
            if tok.len() == 1 {
                if let Some(c) = tok.chars().next() {
                    if c.is_ascii_alphabetic() { cmd = c; i += 1; continue; }
                }
            }
        }
        if !"CcSsQqTt".contains(cmd) { sx = cx; sy = cy; qx = cx; qy = cy; }

        match cmd {
            'M' => { cx = nf!(); cy = nf!(); ox = cx; oy = cy; pb.move_to(cx, cy); cmd = 'L'; }
            'm' => { cx += nf!(); cy += nf!(); ox = cx; oy = cy; pb.move_to(cx, cy); cmd = 'l'; }
            'Z' | 'z' => { pb.close(); cx = ox; cy = oy; }
            'L' => { cx = nf!(); cy = nf!(); pb.line_to(cx, cy); }
            'l' => { cx += nf!(); cy += nf!(); pb.line_to(cx, cy); }
            'H' => { cx = nf!(); pb.line_to(cx, cy); }
            'h' => { cx += nf!(); pb.line_to(cx, cy); }
            'V' => { cy = nf!(); pb.line_to(cx, cy); }
            'v' => { cy += nf!(); pb.line_to(cx, cy); }
            'C' => { let (x1, y1, x2, y2, x, y) = (nf!(), nf!(), nf!(), nf!(), nf!(), nf!()); pb.cubic_to(x1, y1, x2, y2, x, y); sx = x2; sy = y2; cx = x; cy = y; }
            'c' => { let (dx1, dy1, dx2, dy2, dx, dy) = (nf!(), nf!(), nf!(), nf!(), nf!(), nf!()); let (x1, y1, x2, y2, x, y) = (cx + dx1, cy + dy1, cx + dx2, cy + dy2, cx + dx, cy + dy); pb.cubic_to(x1, y1, x2, y2, x, y); sx = x2; sy = y2; cx = x; cy = y; }
            'S' => { let (x2, y2, x, y) = (nf!(), nf!(), nf!(), nf!()); pb.cubic_to(2.0 * cx - sx, 2.0 * cy - sy, x2, y2, x, y); sx = x2; sy = y2; cx = x; cy = y; }
            's' => { let (dx2, dy2, dx, dy) = (nf!(), nf!(), nf!(), nf!()); let (x2, y2, x, y) = (cx + dx2, cy + dy2, cx + dx, cy + dy); pb.cubic_to(2.0 * cx - sx, 2.0 * cy - sy, x2, y2, x, y); sx = x2; sy = y2; cx = x; cy = y; }
            'Q' => { let (x1, y1, x, y) = (nf!(), nf!(), nf!(), nf!()); pb.quad_to(x1, y1, x, y); qx = x1; qy = y1; cx = x; cy = y; }
            'q' => { let (dx1, dy1, dx, dy) = (nf!(), nf!(), nf!(), nf!()); let (x1, y1, x, y) = (cx + dx1, cy + dy1, cx + dx, cy + dy); pb.quad_to(x1, y1, x, y); qx = x1; qy = y1; cx = x; cy = y; }
            'T' => { let (x, y) = (nf!(), nf!()); pb.quad_to(2.0 * cx - qx, 2.0 * cy - qy, x, y); qx = 2.0 * cx - qx; qy = 2.0 * cy - qy; cx = x; cy = y; }
            't' => { let (dx, dy) = (nf!(), nf!()); let (x, y) = (cx + dx, cy + dy); pb.quad_to(2.0 * cx - qx, 2.0 * cy - qy, x, y); qx = 2.0 * cx - qx; qy = 2.0 * cy - qy; cx = x; cy = y; }
            'A' => { let (rx, ry, _, l, sw, x, y) = (nf!(), nf!(), nf!(), nf!() != 0.0, nf!() != 0.0, nf!(), nf!()); arc_to(&mut pb, cx, cy, rx, ry, l, sw, x, y); cx = x; cy = y; }
            'a' => { let (rx, ry, _, l, sw, dx, dy) = (nf!(), nf!(), nf!(), nf!() != 0.0, nf!() != 0.0, nf!(), nf!()); let (x, y) = (cx + dx, cy + dy); arc_to(&mut pb, cx, cy, rx, ry, l, sw, x, y); cx = x; cy = y; }
            _ => { i += 1; }
        }
    }
    pb.finish()
}

fn tokenize_path(d: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut num = String::new();
    let flush = |num: &mut String, out: &mut Vec<String>| {
        let s = num.trim().to_string();
        if !s.is_empty() { out.push(s); }
        num.clear();
    };
    for c in d.chars() {
        match c {
            'A'..='Z' | 'a'..='z' => {
                if (c == 'e' || c == 'E') && !num.is_empty() && num.chars().last().map_or(false, |x| x.is_ascii_digit() || x == '.') {
                    num.push(c);
                } else {
                    flush(&mut num, &mut out);
                    out.push(c.to_string());
                }
            }
            '0'..='9' | '.' => num.push(c),
            '-' => { if num.ends_with('e') || num.ends_with('E') { num.push(c); } else { flush(&mut num, &mut out); num.push(c); } }
            ' ' | '\t' | '\n' | '\r' | ',' => flush(&mut num, &mut out),
            _ => {}
        }
    }
    flush(&mut num, &mut out);
    out
}

// ── arc → cubic bezier ───────────────────────────────────────────────────

fn arc_to(pb: &mut PathBuilder, x1: f32, y1: f32, mut rx: f32, mut ry: f32, large: bool, sweep: bool, x2: f32, y2: f32) {
    if rx == 0.0 || ry == 0.0 { pb.line_to(x2, y2); return; }
    rx = rx.abs(); ry = ry.abs();
    let (dx, dy) = ((x1 - x2) / 2.0, (y1 - y2) / 2.0);
    let lam = dx * dx / (rx * rx) + dy * dy / (ry * ry);
    if lam > 1.0 { let s = lam.sqrt(); rx *= s; ry *= s; }
    let sign = if large == sweep { -1.0f32 } else { 1.0 };
    let num = (rx * rx * ry * ry - rx * rx * dy * dy - ry * ry * dx * dx).max(0.0);
    let den = rx * rx * dy * dy + ry * ry * dx * dx;
    let k = if den == 0.0 { 0.0 } else { sign * (num / den).sqrt() };
    let (cx1, cy1) = (k * rx * dy / ry, k * (-ry) * dx / rx);
    let (cx, cy) = (cx1 + (x1 + x2) / 2.0, cy1 + (y1 + y2) / 2.0);
    let theta1 = ang(1.0, 0.0, (dx - cx1) / rx, (dy - cy1) / ry);
    let mut dth = ang((dx - cx1) / rx, (dy - cy1) / ry, (-dx - cx1) / rx, (-dy - cy1) / ry) % (2.0 * std::f32::consts::PI);
    if !sweep && dth > 0.0 { dth -= 2.0 * std::f32::consts::PI; }
    if sweep && dth < 0.0 { dth += 2.0 * std::f32::consts::PI; }
    let n = ((dth.abs() / (std::f32::consts::PI / 2.0)).ceil() as usize).max(1);
    let dt = dth / n as f32;
    let mut t = theta1;
    for _ in 0..n { arc_seg(pb, cx, cy, rx, ry, t, t + dt); t += dt; }
}
fn ang(ux: f32, uy: f32, vx: f32, vy: f32) -> f32 { (ux * vy - uy * vx).atan2(ux * vx + uy * vy) }
fn arc_seg(pb: &mut PathBuilder, cx: f32, cy: f32, rx: f32, ry: f32, t1: f32, t2: f32) {
    let a = (t2 - t1).sin() * ((4.0 - (t2 - t1).cos()) / 3.0) / (1.0 + (t2 - t1).cos());
    let (c1, s1) = (t1.cos(), t1.sin()); let (c2, s2) = (t2.cos(), t2.sin());
    let (p1x, p1y) = (cx + rx * c1, cy + ry * s1); let (p2x, p2y) = (cx + rx * c2, cy + ry * s2);
    pb.cubic_to(p1x - rx * s1 * a, p1y + ry * c1 * a, p2x + rx * s2 * a, p2y - ry * c2 * a, p2x, p2y);
}

// ── SVG attribute helpers ────────────────────────────────────────────────

fn parse_viewbox(el: &El) -> (f32, f32, f32, f32) {
    el.attr("viewBox").and_then(|s| {
        let v: Vec<f32> = s.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect();
        if v.len() >= 4 { Some((v[0], v[1], v[2], v[3])) } else { None }
    }).unwrap_or((0.0, 0.0, 0.0, 0.0))
}
fn attr_f32(el: &El, attr: &str, fallback: f32) -> f32 { el.attr(attr).map(|s| parse_length(s, fallback)).unwrap_or(fallback) }
fn parse_length(s: &str, vp: f32) -> f32 {
    let s = s.trim();
    if s.ends_with('%') { s.trim_end_matches('%').parse::<f32>().unwrap_or(100.0) / 100.0 * vp }
    else { s.chars().take_while(|c| c.is_ascii_digit() || *c == '.' || *c == '-').collect::<String>().parse().unwrap_or(vp) }
}
fn af(el: &El, attr: &str) -> f32 { parse_f32(el.attr(attr).unwrap_or("0")) }
fn parse_f32(s: &str) -> f32 { s.trim().trim_end_matches("px").parse().unwrap_or(0.0) }
fn is_hidden(el: &El) -> bool {
    let s = el.attr("style").unwrap_or("");
    style_prop(s, "display") == Some("none") || style_prop(s, "visibility") == Some("hidden")
        || el.attr("display") == Some("none") || el.attr("visibility") == Some("hidden")
}
