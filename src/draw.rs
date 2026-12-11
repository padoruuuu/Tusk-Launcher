//! Tiny software painter. Pixels are premultiplied ARGB8888 (`0xAARRGGBB`),
//! which is exactly what `wl_shm` expects. All coordinates passed to the
//! drawing calls are *logical*; the canvas multiplies them by `scale`.

use crate::theme::Rgba;
use ab_glyph::{point, Font as _, FontVec, PxScale, ScaleFont as _};
use std::path::{Path, PathBuf};

// ── geometry ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect { pub x: f32, pub y: f32, pub w: f32, pub h: f32 }

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect { Rect { x, y, w, h } }
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }
    pub fn right(&self)  -> f32 { self.x + self.w }
    pub fn bottom(&self) -> f32 { self.y + self.h }
    pub fn cy(&self)     -> f32 { self.y + self.h * 0.5 }
    pub fn cx(&self)     -> f32 { self.x + self.w * 0.5 }
}

// ── images ───────────────────────────────────────────────────────────────────

/// Decoded image, premultiplied ARGB.
pub struct Image { pub w: u32, pub h: u32, pub px: Vec<u32> }

impl Image {
    /// From straight-alpha RGBA bytes.
    pub fn from_rgba(rgba: &[u8], w: u32, h: u32) -> Image {
        let n = (w as usize) * (h as usize);
        let mut px = Vec::with_capacity(n);
        for c in rgba.chunks_exact(4).take(n) {
            let a = c[3] as u32;
            let m = |v: u8| (v as u32 * a + 127) / 255;
            px.push(a << 24 | m(c[0]) << 16 | m(c[1]) << 8 | m(c[2]));
        }
        px.resize(n, 0);
        Image { w, h, px }
    }

    fn texel(&self, x: i32, y: i32) -> [f32; 4] {
        let x = x.clamp(0, self.w as i32 - 1) as usize;
        let y = y.clamp(0, self.h as i32 - 1) as usize;
        let p = self.px[y * self.w as usize + x];
        [(p >> 24) as f32, (p >> 16 & 255) as f32, (p >> 8 & 255) as f32, (p & 255) as f32]
    }

    /// Bilinear sample at (u, v) in texel units; returns [a, r, g, b] premultiplied.
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let (u, v) = (u - 0.5, v - 0.5);
        let (x0, y0) = (u.floor(), v.floor());
        let (fx, fy) = (u - x0, v - y0);
        let (x0, y0) = (x0 as i32, y0 as i32);
        let (a, b, c, d) = (self.texel(x0, y0), self.texel(x0 + 1, y0), self.texel(x0, y0 + 1), self.texel(x0 + 1, y0 + 1));
        let mut o = [0.0; 4];
        for i in 0..4 {
            o[i] = (a[i] * (1.0 - fx) + b[i] * fx) * (1.0 - fy) + (c[i] * (1.0 - fx) + d[i] * fx) * fy;
        }
        o
    }
}

// ── canvas ───────────────────────────────────────────────────────────────────

pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub scale: f32,
    pub px: Vec<u32>,
    clip: [i32; 4], // physical x0, y0, x1, y1
}

impl Canvas {
    pub fn new(w: usize, h: usize, scale: f32) -> Canvas {
        Canvas { w, h, scale, px: vec![0; w * h], clip: [0, 0, w as i32, h as i32] }
    }

    pub fn clear(&mut self) { self.px.fill(0); }

    /// Restrict drawing to `r` (logical) until the next `set_clip`/`reset_clip`.
    pub fn set_clip(&mut self, r: Rect) {
        let s = self.scale;
        self.clip = [
            ((r.x * s).floor() as i32).max(0),
            ((r.y * s).floor() as i32).max(0),
            ((r.right() * s).ceil() as i32).min(self.w as i32),
            ((r.bottom() * s).ceil() as i32).min(self.h as i32),
        ];
    }
    pub fn reset_clip(&mut self) { self.clip = [0, 0, self.w as i32, self.h as i32]; }

    #[inline]
    fn blend(&mut self, x: i32, y: i32, c: Rgba, cov: f32) {
        if x < self.clip[0] || y < self.clip[1] || x >= self.clip[2] || y >= self.clip[3] { return; }
        let a = c.a as f32 / 255.0 * cov;
        if a <= 0.0 { return; }
        let i = y as usize * self.w + x as usize;
        let d = self.px[i];
        let inv = 1.0 - a;
        let out = |s: u8, d: u32| (s as f32 * a + d as f32 * inv).round().min(255.0) as u32;
        let oa = (255.0 * a + (d >> 24) as f32 * inv).round().min(255.0) as u32;
        self.px[i] = oa << 24 | out(c.r, d >> 16 & 255) << 16 | out(c.g, d >> 8 & 255) << 8 | out(c.b, d & 255);
    }

    /// Blend a premultiplied [a,r,g,b] float pixel scaled by `k`.
    #[inline]
    fn blend_premul(&mut self, x: i32, y: i32, p: [f32; 4], k: f32) {
        if x < self.clip[0] || y < self.clip[1] || x >= self.clip[2] || y >= self.clip[3] { return; }
        let i = y as usize * self.w + x as usize;
        let d = self.px[i];
        let inv = 1.0 - p[0] / 255.0 * k;
        let ch = |s: f32, d: u32| (s * k + d as f32 * inv).round().min(255.0) as u32;
        self.px[i] = ch(p[0], d >> 24) << 24 | ch(p[1], d >> 16 & 255) << 16 | ch(p[2], d >> 8 & 255) << 8 | ch(p[3], d & 255);
    }

    /// Run `cov(px, py)` over the bounding box of `r` (logical, grown by 1px).
    fn scan(&mut self, r: Rect, c: Rgba, cov: impl Fn(f32, f32) -> f32) {
        if c.a == 0 { return; }
        let s = self.scale;
        let x0 = ((r.x * s).floor() as i32 - 1).max(self.clip[0]);
        let y0 = ((r.y * s).floor() as i32 - 1).max(self.clip[1]);
        let x1 = ((r.right() * s).ceil() as i32 + 1).min(self.clip[2]);
        let y1 = ((r.bottom() * s).ceil() as i32 + 1).min(self.clip[3]);
        for y in y0..y1 {
            for x in x0..x1 {
                let k = cov(x as f32 + 0.5, y as f32 + 0.5);
                if k > 0.0 { self.blend(x, y, c, k); }
            }
        }
    }

    /// Signed distance (physical px) from (px,py) to a rounded rect.
    fn sdf(r: Rect, rad: f32, s: f32, px: f32, py: f32) -> f32 {
        let (hw, hh) = (r.w * s * 0.5, r.h * s * 0.5);
        let rad = (rad * s).min(hw).min(hh);
        let (qx, qy) = ((px - r.cx() * s).abs() - (hw - rad), (py - r.cy() * s).abs() - (hh - rad));
        (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - rad
    }

    pub fn fill_rrect(&mut self, r: Rect, rad: f32, c: Rgba) {
        let s = self.scale;
        self.scan(r, c, |x, y| (0.5 - Self::sdf(r, rad, s, x, y)).clamp(0.0, 1.0));
    }

    pub fn stroke_rrect(&mut self, r: Rect, rad: f32, thick: f32, c: Rgba) {
        let (s, t) = (self.scale, thick * self.scale);
        self.scan(r, c, |x, y| {
            let d = Self::sdf(r, rad, s, x, y);
            (t * 0.5 + 0.5 - (d + t * 0.5).abs()).clamp(0.0, 1.0)
        });
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, rad: f32, c: Rgba) {
        let s = self.scale;
        let r = Rect::new(cx - rad, cy - rad, rad * 2.0, rad * 2.0);
        self.scan(r, c, |x, y| (0.5 - ((x - cx * s).hypot(y - cy * s) - rad * s)).clamp(0.0, 1.0));
    }

    /// Anti-aliased triangle (logical vertices).
    pub fn fill_tri(&mut self, v: [(f32, f32); 3], c: Rgba) {
        let sc = self.scale;
        let mut p = v.map(|(x, y)| (x * sc, y * sc));
        let area = (p[1].0 - p[0].0) * (p[2].1 - p[0].1) - (p[1].1 - p[0].1) * (p[2].0 - p[0].0);
        if area < 0.0 { p.swap(1, 2); }
        let (minx, maxx) = (v.iter().map(|q| q.0).fold(f32::MAX, f32::min), v.iter().map(|q| q.0).fold(f32::MIN, f32::max));
        let (miny, maxy) = (v.iter().map(|q| q.1).fold(f32::MAX, f32::min), v.iter().map(|q| q.1).fold(f32::MIN, f32::max));
        let r = Rect::new(minx, miny, maxx - minx, maxy - miny);
        self.scan(r, c, |x, y| {
            let mut d = f32::MAX;
            for i in 0..3 {
                let (a, b) = (p[i], p[(i + 1) % 3]);
                let len = (b.0 - a.0).hypot(b.1 - a.1).max(1e-6);
                d = d.min(((b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0)) / len);
            }
            (0.5 + d).clamp(0.0, 1.0)
        });
    }

    /// Draw `img` stretched into `dst` (logical). `uv` = (u0, v0, u1, v1) in 0..1.
    pub fn image(&mut self, img: &Image, dst: Rect, uv: (f32, f32, f32, f32), alpha: f32) {
        if img.w == 0 || img.h == 0 || dst.w <= 0.0 || dst.h <= 0.0 { return; }
        let s = self.scale;
        let (dx0, dy0, dw, dh) = (dst.x * s, dst.y * s, dst.w * s, dst.h * s);
        let (sw, sh) = ((uv.2 - uv.0) * img.w as f32, (uv.3 - uv.1) * img.h as f32);
        // Downscaling: average n×n sub-samples per destination pixel.
        let n = ((sw / dw).max(sh / dh).ceil() as i32).clamp(1, 4);
        let x0 = (dx0.floor() as i32).max(self.clip[0]);
        let y0 = (dy0.floor() as i32).max(self.clip[1]);
        let x1 = ((dx0 + dw).ceil() as i32).min(self.clip[2]);
        let y1 = ((dy0 + dh).ceil() as i32).min(self.clip[3]);
        for y in y0..y1 {
            for x in x0..x1 {
                let mut acc = [0.0f32; 4];
                for j in 0..n {
                    for i in 0..n {
                        let fx = x as f32 + (i as f32 + 0.5) / n as f32;
                        let fy = y as f32 + (j as f32 + 0.5) / n as f32;
                        let u = uv.0 * img.w as f32 + (fx - dx0) / dw * sw;
                        let v = uv.1 * img.h as f32 + (fy - dy0) / dh * sh;
                        let p = img.sample(u, v);
                        for k in 0..4 { acc[k] += p[k]; }
                    }
                }
                let inv = 1.0 / (n * n) as f32;
                for k in 0..4 { acc[k] *= inv; }
                // Edge coverage so fractional destination rects don't alias.
                let cx = ((x as f32 + 1.0).min(dx0 + dw) - (x as f32).max(dx0)).clamp(0.0, 1.0);
                let cy = ((y as f32 + 1.0).min(dy0 + dh) - (y as f32).max(dy0)).clamp(0.0, 1.0);
                self.blend_premul(x, y, acc, alpha * cx * cy);
            }
        }
    }
}

// ── fonts ────────────────────────────────────────────────────────────────────

pub struct Font { f: FontVec }

const PREFERRED: &[&str] = &[
    "notosans-regular.ttf", "dejavusans.ttf", "liberationsans-regular.ttf", "roboto-regular.ttf",
    "inter-regular.ttf", "ubuntu-r.ttf", "cantarell-regular.otf", "freesans.ttf", "arimo-regular.ttf",
];
const AVOID: &[&str] = &["bold", "italic", "oblique", "mono", "emoji", "symbol", "cjk", "icon", "awesome", "condensed", "narrow", "light", "thin", "black"];

fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.filter_map(Result::ok) {
        let p = e.path();
        if p.is_dir() { if depth > 0 { walk(&p, depth - 1, out); } }
        else if matches!(p.extension().and_then(|x| x.to_str()).map(str::to_ascii_lowercase).as_deref(), Some("ttf") | Some("otf")) {
            out.push(p);
        }
    }
}

/// Pick a font file: the configured one, else a well-known sans, else any
/// regular-looking .ttf/.otf under the standard font directories.
pub fn find_font(configured: &str) -> Option<PathBuf> {
    if !configured.is_empty() && Path::new(configured).is_file() { return Some(configured.into()); }
    let home = std::env::var("HOME").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = vec![format!("{home}/.local/share/fonts").into(), format!("{home}/.fonts").into()];
    dirs.extend(crate::paths::data_dirs().into_iter().map(|d| d.join("fonts")));
    let mut files = Vec::new();
    for d in &dirs { walk(d, 5, &mut files); }
    let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    for want in PREFERRED {
        if let Some(p) = files.iter().find(|p| name(p) == *want) { return Some(p.clone()); }
    }
    files.iter().find(|p| { let n = name(p); !AVOID.iter().any(|a| n.contains(a)) }).cloned()
        .or_else(|| files.into_iter().next())
}

impl Font {
    pub fn load(configured: &str) -> Option<Font> {
        let data = std::fs::read(find_font(configured)?).ok()?;
        Some(Font { f: FontVec::try_from_vec(data).ok()? })
    }

    pub fn has(&self, c: char) -> bool { self.f.glyph_id(c).0 != 0 }

    pub fn line_h(&self, size: f32) -> f32 {
        let sf = self.f.as_scaled(PxScale::from(size));
        sf.ascent() - sf.descent()
    }

    pub fn width(&self, s: &str, size: f32) -> f32 {
        let sf = self.f.as_scaled(PxScale::from(size));
        let (mut w, mut prev) = (0.0, None);
        for c in s.chars() {
            let id = sf.glyph_id(c);
            if let Some(p) = prev { w += sf.kern(p, id); }
            w += sf.h_advance(id);
            prev = Some(id);
        }
        w
    }

    /// Longest prefix of `s` that fits `max_w`, with `…` appended if cut.
    pub fn truncate(&self, s: &str, size: f32, max_w: f32) -> String {
        if self.width(s, size) <= max_w { return s.to_string(); }
        let limit = (max_w - self.width("…", size)).max(0.0);
        let mut out = String::new();
        for c in s.chars() {
            out.push(c);
            if self.width(&out, size) > limit { out.pop(); break; }
        }
        out.push('…');
        out
    }

    /// Draw `s` with its left edge at `x` and its line vertically centred on `cy`.
    pub fn draw(&self, cv: &mut Canvas, s: &str, x: f32, cy: f32, size: f32, c: Rgba) {
        let sc = cv.scale;
        let sf = self.f.as_scaled(PxScale::from(size * sc));
        let baseline = cy * sc + (sf.ascent() + sf.descent()) * 0.5;
        let (mut pen, mut prev) = (x * sc, None);
        for ch in s.chars() {
            let id = sf.glyph_id(ch);
            if let Some(p) = prev { pen += sf.kern(p, id); }
            let glyph = id.with_scale_and_position(PxScale::from(size * sc), point(pen, baseline));
            pen += sf.h_advance(id);
            prev = Some(id);
            if let Some(og) = self.f.outline_glyph(glyph) {
                let b = og.px_bounds();
                og.draw(|gx, gy, cov| cv.blend(b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32, c, cov));
            }
        }
    }
}
