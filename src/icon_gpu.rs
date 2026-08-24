//! GPU-backed icon loading — the "suckless" replacement for tiny-skia/resvg/`image`.
//!
//! Pipeline: decode PNG → raw RGBA8 bytes (via the tiny, dependency-free
//! `png` crate) → `wgpu::Texture` (via `queue.write_texture`, zero CPU
//! rasterization) → `egui::TextureId` (via `egui_wgpu::Renderer`, which is
//! the wgpu backend `eframe` already runs egui's own UI through — no second
//! renderer, no duplicated device/queue).
//!
//! ## Why this doesn't hand-roll a second render pipeline
//!
//! This app renders through `eframe`/`egui`, and `eframe`'s wgpu backend
//! (`egui_wgpu::Renderer`) *is* a `texture_2d<f32>` + `sampler` pipeline
//! sampling straight-alpha-blended quads — precisely what a hand-rolled icon
//! shader would be. `Renderer::register_native_texture` takes a
//! `wgpu::TextureView` we created ourselves and builds exactly the
//! `wgpu::BindGroupLayout` / `wgpu::BindGroup` described below internally,
//! then hands back an `egui::TextureId` we can draw with `ui.painter().image(..)`
//! like any other texture — with zero extra CPU-side copies through
//! `egui::ColorImage`.
//!
//! Running a second, independent wgpu render pipeline alongside egui's would
//! mean a second bind group layout, a second pass, and manual coordination
//! with egui's clipping/scissor state for no benefit — so this module
//! reuses egui's pipeline for actual drawing. The [`reference`] submodule at
//! the bottom of this file spells out the equivalent fully-custom
//! `BindGroupLayout` / `BindGroup` / WGSL shader explicitly, for the day you
//! render icons outside of egui.

use std::io;
use std::path::Path;

use eframe::egui;
use eframe::egui_wgpu;

use crate::svg_raster;

// ── errors ───────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum IconError {
    Io(io::Error),
    Decode(png::DecodingError),
    Encode(png::EncodingError),
    Unsupported(&'static str),
}

impl std::fmt::Display for IconError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IconError::Io(e)          => write!(f, "io error: {e}"),
            IconError::Decode(e)      => write!(f, "png decode error: {e}"),
            IconError::Encode(e)      => write!(f, "png encode error: {e}"),
            IconError::Unsupported(s) => write!(f, "unsupported png: {s}"),
        }
    }
}
impl std::error::Error for IconError {}
impl From<io::Error> for IconError {
    fn from(e: io::Error) -> Self { IconError::Io(e) }
}
impl From<png::DecodingError> for IconError {
    fn from(e: png::DecodingError) -> Self { IconError::Decode(e) }
}
impl From<png::EncodingError> for IconError {
    fn from(e: png::EncodingError) -> Self { IconError::Encode(e) }
}

// ── (1) PNG decoding → raw RGBA8 bytes ──────────────────────────────────────

/// Decode a PNG file straight into raw, 8-bit-per-channel, straight-alpha
/// RGBA bytes — the exact `[u8]` layout `queue.write_texture` expects for a
/// `Rgba8Unorm` texture. No intermediate `image::DynamicImage`, no
/// heavyweight color-management, no CPU compositing.
///
/// Handles every PNG color type the format allows, including palette images
/// with a `tRNS` transparency chunk:
/// - `EXPAND` widens sub-8-bit grayscale and palette images to 8-bit and
///   turns `tRNS` chunks on palette images into a real alpha channel.
/// - `STRIP_16` drops 16-bit-per-channel PNGs down to 8-bit (nothing here
///   needs more precision than a GPU-sampled icon can show anyway).
///
/// Whatever color type falls out of that (`Rgba`, `Rgb`, `GrayscaleAlpha`,
/// or `Grayscale`) is then widened to RGBA in one pass below.
pub fn load_png_bytes(path: &Path) -> Result<(Vec<u8>, u32, u32), IconError> {
    let file = io::BufReader::new(std::fs::File::open(path)?);

    let mut decoder = png::Decoder::new(file);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;

    let mut buf = vec![0u8; reader.output_buffer_size().ok_or(IconError::Unsupported("empty PNG"))?];
    let info = reader.next_frame(&mut buf)?;
    let (width, height) = (info.width, info.height);
    buf.truncate(info.buffer_size());

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(buf.len() / 3 * 4);
            for px in buf.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(buf.len() * 2);
            for px in buf.chunks_exact(2) {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(buf.len() * 4);
            for &v in &buf {
                out.extend_from_slice(&[v, v, v, 255]);
            }
            out
        }
        // normalize_to_color8() expands palettes, so this only fires if the
        // PNG has no PLTE chunk at all — malformed input.
        png::ColorType::Indexed => return Err(IconError::Unsupported("indexed PNG missing PLTE chunk")),
    };

    Ok((rgba, width, height))
}

// ── (2) raw RGBA8 bytes → wgpu::Texture ─────────────────────────────────────

/// Upload raw RGBA8 pixel bytes straight into GPU memory as a
/// `wgpu::Texture` and return a view onto it. One allocation, one copy —
/// no staging through a CPU-side image type.
pub fn create_gpu_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    rgba_bytes: &[u8],
    width: u32,
    height: u32,
) -> wgpu::TextureView {
    let size = wgpu::Extent3d { width, height, depth_or_array_layers: 1 };

    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("tusk-launcher::icon_texture"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        // egui_wgpu::Renderer::register_native_texture requires Rgba8Unorm —
        // egui's own shader does its color-space handling itself, so an
        // Rgba8UnormSrgb view would double-correct. If you're driving your
        // own pipeline (see `reference` below) either format works; pick
        // Rgba8UnormSrgb there if your icons are authored in sRGB and you
        // want the GPU to linearize them for you on sample.
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });

    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        rgba_bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4 * width),
            rows_per_image: Some(height),
        },
        size,
    );

    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

// ── (3) glue: register with egui's renderer ─────────────────────────────────

/// A texture we uploaded to the GPU ourselves, registered with egui's
/// renderer. Deliberately mirrors the two `egui::TextureHandle` methods this
/// codebase actually calls (`id()`, `size_vec2()`) so it drops into existing
/// `ui.painter().image(tex.id(), ..)` call sites unchanged — the difference
/// is entirely in how the bytes got onto the GPU.
///
/// Unlike `TextureHandle`, this does **not** free itself on drop (there's no
/// refcounting) — call [`IconManager`]'s cache eviction path or
/// `free_texture` explicitly when a texture is replaced or no longer needed.
///
/// [`IconManager`]: crate::app_launcher::IconManager
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuTexture {
    id:   egui::TextureId,
    size: egui::Vec2,
}

impl GpuTexture {
    pub fn id(&self) -> egui::TextureId { self.id }
    pub fn size_vec2(&self) -> egui::Vec2 { self.size }
}

/// Decode+upload+register in one call: raw RGBA8 bytes in, a texture egui
/// can draw out. Used both for file-backed icons (after [`load_png_bytes`])
/// and for tray icons that already arrive as raw RGBA over D-Bus.
///
/// Premultiplies alpha before upload — see [`premultiply_alpha`] for why
/// this isn't optional.
pub fn upload_rgba(
    render_state: &egui_wgpu::RenderState,
    rgba_bytes: &[u8],
    width: u32,
    height: u32,
) -> GpuTexture {
    let mut premultiplied = rgba_bytes.to_vec();
    premultiply_alpha(&mut premultiplied);
    let view = create_gpu_texture(&render_state.device, &render_state.queue, &premultiplied, width, height);
    let id = render_state
        .renderer
        .write()
        .register_native_texture(&render_state.device, &view, wgpu::FilterMode::Linear);
    GpuTexture { id, size: egui::vec2(width as f32, height as f32) }
}

/// Premultiply straight (PNG-native) alpha into RGB, in place.
///
/// Root cause of "transparent PNG corners render as an opaque square"-type
/// bugs: egui's own wgpu shader does `out_color = vertex_color * tex_sample`
/// and blends with `src_factor: One, dst_factor: OneMinusSrcAlpha` — the
/// standard premultiplied-alpha "over" equation, which only cancels a
/// transparent pixel's contribution correctly if that pixel's RGB was
/// already scaled down by its own alpha *before* it reached the GPU. Going
/// through `ctx.load_texture` normally, `egui::ColorImage::from_rgba_unmultiplied`
/// does exactly this conversion for you. This module bypasses that path
/// (registering a texture we built ourselves via `queue.write_texture`
/// straight into `egui_wgpu::Renderer`), so it has to do the same
/// conversion itself — otherwise any pixel with partial or zero alpha that
/// still carries a stray RGB value (extremely common: encoders don't zero
/// RGB under alpha=0, and antialiased edges routinely bleed opaque edge
/// color into low-alpha pixels) gets added on top of whatever's behind it
/// at full strength instead of fading out, so a circular icon's
/// "transparent" corners show through as an opaque square instead of
/// vanishing.
fn premultiply_alpha(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        px[0] = ((px[0] as u32 * a) / 255) as u8;
        px[1] = ((px[1] as u32 * a) / 255) as u8;
        px[2] = ((px[2] as u32 * a) / 255) as u8;
    }
}

#[cfg(test)]
mod premultiply_tests {
    use super::premultiply_alpha;

    #[test]
    fn zero_alpha_zeroes_rgb_regardless_of_stored_color() {
        // A "transparent" pixel that still carries leftover white from
        // export — exactly the case that renders as a phantom square.
        let mut px = [255u8, 255, 255, 0];
        premultiply_alpha(&mut px);
        assert_eq!(px, [0, 0, 0, 0]);
    }

    #[test]
    fn full_alpha_is_unchanged() {
        let mut px = [10u8, 20, 30, 255];
        premultiply_alpha(&mut px);
        assert_eq!(px, [10, 20, 30, 255]);
    }

    #[test]
    fn half_alpha_scales_rgb_by_half() {
        let mut px = [200u8, 100, 50, 128];
        premultiply_alpha(&mut px);
        assert_eq!(px, [(200 * 128 / 255) as u8, (100 * 128 / 255) as u8, (50 * 128 / 255) as u8, 128]);
    }
}

/// Release a previously-uploaded icon texture's GPU memory. Native textures
/// (unlike `egui::TextureHandle`) aren't refcounted, so callers must free
/// them explicitly when replacing or evicting a cache entry.
pub fn free_texture(render_state: &egui_wgpu::RenderState, tex: GpuTexture) {
    render_state.renderer.write().free_texture(&tex.id());
}

/// Convenience wrapper: read a PNG from disk and get back a ready-to-draw
/// GPU texture in one call.
#[allow(dead_code)]
pub fn load_png_texture(render_state: &egui_wgpu::RenderState, path: &Path) -> Result<GpuTexture, IconError> {
    let (rgba, w, h) = load_png_bytes(path)?;
    Ok(upload_rgba(render_state, &rgba, w, h))
}

// ── (5) on-the-fly SVG → PNG conversion, with a disk cache ────────────────
//
// The GPU pipeline above only ever sees PNGs — this is the "external cache
// layer" that produces them. It's deliberately not resvg/tiny-skia: SVG
// icons are decoded with the tiny hand-rolled rasterizer in
// `crate::svg_raster` (std only) and the resulting RGBA8 buffer is written
// straight to a `.png` on disk with the same `png` crate already used for
// decoding, so no additional encoder dependency is pulled in either.
//
// Conversion happens once per icon per size: the cache key folds in the
// source file's mtime and the target pixel size, so an icon theme update
// invalidates automatically and re-rendering at a different UI scale just
// adds a second cache entry rather than clobbering the first.

/// Load bytes for any supported icon file, converting SVG to a cached PNG
/// on the fly if needed. `cache_dir` is created if it doesn't exist.
///
/// - `.png` → decoded directly via [`load_png_bytes`].
/// - `.svg` → rasterized via `crate::svg_raster::rasterize` at `target_px`,
///   written to `cache_dir` as a real PNG (so the *next* launch skips
///   rasterizing entirely), then returned.
/// - anything else → [`IconError::Unsupported`] (`.ico` is handled
///   separately in `app_launcher::IconManager`, which already owns the
///   `ico` crate dependency).
pub fn load_or_convert_icon_bytes(path: &Path, cache_dir: &Path, target_px: u32) -> Result<(Vec<u8>, u32, u32), IconError> {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) {
        Some(ext) if ext == "png" => load_png_bytes(path),
        Some(ext) if ext == "svg" => {
            let cached = svg_cache_path(path, cache_dir, target_px)?;
            if is_fresh(&cached, path) {
                if let Ok(bytes) = load_png_bytes(&cached) { return Ok(bytes); }
                // Cache file is present but unreadable/corrupt — fall through and re-render.
            }
            let svg_bytes = std::fs::read(path)?;
            let (rgba, w, h) = svg_raster::rasterize(&svg_bytes, target_px)
                .map_err(|_| IconError::Unsupported("svg rasterization failed"))?;
            let _ = write_png_cache(&cached, &rgba, w, h); // best-effort; a failed cache write shouldn't block showing the icon
            Ok((rgba, w, h))
        }
        _ => Err(IconError::Unsupported("expected a .png or .svg icon path")),
    }
}

fn svg_cache_path(src: &Path, cache_dir: &Path, target_px: u32) -> Result<std::path::PathBuf, IconError> {
    std::fs::create_dir_all(cache_dir)?;
    // FNV-1a: tiny, dependency-free, plenty good for a cache-bucket hash.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in src.as_os_str().to_string_lossy().bytes() { hash ^= b as u64; hash = hash.wrapping_mul(0x100000001b3); }
    Ok(cache_dir.join(format!("{hash:016x}-{target_px}.png")))
}

/// A cache entry is fresh if it exists and is newer than the source SVG —
/// covers icon-theme upgrades and edited/replaced SVGs without needing to
/// hash file contents.
fn is_fresh(cached: &Path, src: &Path) -> bool {
    let (Ok(c), Ok(s)) = (std::fs::metadata(cached), std::fs::metadata(src)) else { return false };
    let (Ok(ct), Ok(st)) = (c.modified(), s.modified()) else { return false };
    ct >= st
}

/// Encode a raw RGBA8 buffer straight to a `.png` file — the write-side
/// counterpart of [`load_png_bytes`], using the same `png` crate so this
/// cache layer adds zero new dependencies.
fn write_png_cache(dest: &Path, rgba: &[u8], width: u32, height: u32) -> Result<(), IconError> {
    let tmp = dest.with_extension("png.tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut encoder = png::Encoder::new(io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgba)?;
    }
    // Atomic rename so a reader never sees a half-written cache file.
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

// ── (4) reference: a fully custom bind group / pipeline / WGSL shader ──────

/// Reference implementation of the bind-group layout, bind group, and WGSL
/// shader an icon-sampling pipeline needs — spelled out explicitly for use
/// **outside** of egui (egui_wgpu already builds the equivalent internally
/// when you call [`upload_rgba`] above, so nothing here is wired into the
/// running app). Kept as a compiling, documented reference in case this
/// launcher ever renders a surface egui doesn't own.
#[allow(dead_code)]
pub mod reference {
    /// `texture_2d<f32>` + `sampler`, alpha-blended over a flat textured
    /// quad. This is functionally identical to what egui's own shader does
    /// for a textured mesh — written out explicitly.
    pub const ICON_SHADER_WGSL: &str = r#"
struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

// Fullscreen-quad-style vertex shader: 4 vertices, drawn as a triangle strip.
@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    var positions = array<vec2<f32>, 4>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>( 1.0, -1.0),
    );
    var uvs = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    var out: VertexOut;
    out.clip_position = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

@group(0) @binding(0) var icon_texture: texture_2d<f32>;
@group(0) @binding(1) var icon_sampler: sampler;

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    // Straight (non-premultiplied) alpha, as produced by load_png_bytes.
    return textureSample(icon_texture, icon_sampler, in.uv);
}
"#;

    /// The `BindGroupLayout` the shader above expects: binding 0 is the
    /// sampled texture, binding 1 is the sampler, both fragment-stage only.
    pub fn create_icon_bind_group_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
        device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("icon_bind_group_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        })
    }

    /// Build the sampler + bind group that pairs one icon texture view with
    /// the layout above, ready to bind at `@group(0)` before drawing the quad.
    pub fn create_icon_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        texture_view: &wgpu::TextureView,
    ) -> (wgpu::Sampler, wgpu::BindGroup) {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("icon_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("icon_bind_group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(texture_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
            ],
        });

        (sampler, bind_group)
    }
}
