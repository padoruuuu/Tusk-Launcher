//! Icon loading: PNG / SVG / ICO files and raw D-Bus pixmaps become premultiplied
//! `Image`s the software painter can blit. SVG is rasterised by the small
//! dependency-free rasteriser in `svg_raster` and cached on disk as a PNG.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    rc::Rc,
    time::SystemTime,
};

use crate::{draw::Image, svg_raster, theme::Config};
use crate::app_launcher::resolve_icon_path;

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


// ── SVG / PNG dispatch + on-disk cache ──────────────────────────────────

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


fn load_ico(path: &str) -> Result<(Vec<u8>, u32, u32), Box<dyn std::error::Error>> {
    let file  = std::fs::File::open(path)?;
    let icon  = ico::IconDir::read(file)?;
    // Pick the largest entry.
    let entry = icon.entries().iter().max_by_key(|e| e.width() as u32 * e.height() as u32)
        .ok_or("empty ICO")?;
    let img   = entry.decode()?;
    let (w, h) = (img.width(), img.height());
    Ok((img.rgba_data().to_vec(), w, h))
}

// ── cache ────────────────────────────────────────────────────────────────

/// Path-keyed image cache; reloads a file when its mtime changes.
pub struct IconManager {
    images:    HashMap<String, (Option<SystemTime>, Rc<Image>)>,
    cache_dir: PathBuf,
}

impl IconManager {
    pub fn new(cache_dir: PathBuf) -> Self { Self { images: HashMap::new(), cache_dir } }

    pub fn get(&mut self, icon_path: &str) -> Rc<Image> {
        let mtime = std::fs::metadata(icon_path).and_then(|m| m.modified()).ok();
        if let Some((t, img)) = self.images.get(icon_path) {
            if *t == mtime { return Rc::clone(img); }
        }
        let img = Rc::new(match Self::load_bytes(icon_path, &self.cache_dir) {
            Ok((rgba, w, h)) => Image::from_rgba(&rgba, w, h),
            Err(_)           => Image::from_rgba(&[127u8; 16 * 16 * 4], 16, 16), // grey placeholder
        });
        self.images.insert(icon_path.to_owned(), (mtime, Rc::clone(&img)));
        img
    }

    /// Decode any supported icon file to straight RGBA8 bytes.
    fn load_bytes(path: &str, cache_dir: &Path) -> Result<(Vec<u8>, u32, u32), Box<dyn std::error::Error>> {
        let p = Path::new(path);
        match p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
            Some("ico") => load_ico(path).or_else(|_| Ok(load_png_bytes(p)?)),
            _ => Ok(load_or_convert_icon_bytes(p, cache_dir, 32)?),
        }
    }
}


// ── tray icon name lookup ────────────────────────────────────────────────

pub fn resolve_tray_icon_name(name: &str, app_theme_path: Option<&str>, config: &Config) -> Option<String> {
    if name.is_empty() { return None; }

    if name.starts_with('/') {
        if std::path::Path::new(name).exists() { return Some(name.to_string()); }
        for ext in &["png", "svg", "xpm"] {
            let p = format!("{name}.{ext}");
            if std::path::Path::new(&p).exists() { return Some(p); }
        }
    }

    const EXTS:  &[&str] = &["png", "svg", "xpm"];
    // Both "WxH" (hicolor/GNOME/Papirus) and bare-number (KDE Breeze/Oxygen)
    // size-directory conventions, plus the two non-numeric special dirs.
    const SIZES: &[&str] = &[
        "256x256", "128x128", "64x64", "48x48", "32x32", "24x24", "22x22", "16x16",
        "256", "128", "64", "48", "32", "24", "22", "16",
        "scalable", "symbolic",
    ];
    const CATS: &[&str] = &[
        "apps", "status", "devices", "actions", "categories",
        "emblems", "mimetypes", "places", "panel", "notifications",
    ];
    // Tried even if not installed (a missing dir just fails an `exists()`
    // check almost for free); actual theme dirs present on disk are also
    // discovered dynamically below and take priority.
    const THEMES: &[&str] = &[
        "hicolor", "Papirus", "Papirus-Dark", "Papirus-Light",
        "Adwaita", "breeze", "breeze-dark", "gnome", "locolor",
        "oxygen", "Tango", "elementary", "Humanity",
        "Yaru", "Numix", "Numix-Circle", "Arc", "Flat-Remix",
        "WhiteSur", "Qogir", "Nordic", "Vimix", "McMojave-circle",
    ];

    // Also try suffix-stripped/appended variants:
    //  - "...-panel" / "...-rtl" / "...-ltr" -> stripped (directional/panel variants)
    //  - "...-symbolic" -> stripped, and conversely a bare name -> "...-symbolic"
    //    appended, since modern Adwaita ships *only* "-symbolic" files (with the
    //    suffix baked into the filename even inside the "symbolic" directory)
    //    even though apps often report the bare name.
    let stripped = name.strip_suffix("-panel")
        .or_else(|| name.strip_suffix("-symbolic"))
        .or_else(|| name.strip_suffix("-rtl"))
        .or_else(|| name.strip_suffix("-ltr"));
    let mut candidates: Vec<String> = std::iter::once(name.to_string())
        .chain(stripped.map(str::to_string))
        .collect();
    // "foo.png" style names: also try the bare stem.
    if let Some((stem, ext)) = name.rsplit_once('.') {
        if EXTS.contains(&ext.to_ascii_lowercase().as_str()) && !stem.is_empty() {
            candidates.push(stem.to_string());
        }
    }
    if !name.ends_with("-symbolic") {
        candidates.push(format!("{name}-symbolic"));
    }

    // Real icon-theme directory trees (as opposed to app_theme_path below,
    // which is an app-specific flat dir, not a themed tree).
    let mut theme_roots: Vec<std::path::PathBuf> = Vec::new();
    // libappindicator/KStatusNotifierItem's IconThemePath is an icon-theme
    // root (hicolor/22x22/apps/...), not only a flat folder.
    if let Some(p) = app_theme_path.filter(|p| !p.is_empty()) {
        theme_roots.push(std::path::PathBuf::from(p));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let h = std::path::Path::new(&home);
        theme_roots.push(h.join(".local/share/icons"));
        theme_roots.push(h.join(".icons"));
    }
    theme_roots.push("/usr/share/icons".into());
    theme_roots.push("/usr/local/share/icons".into());

    // Theme name candidates: whatever theme directories actually exist on
    // disk (covers any theme regardless of name), unioned with the hardcoded
    // list above as a safety net.
    let mut themes: Vec<String> = Vec::new();
    for root in &theme_roots {
        if let Ok(rd) = std::fs::read_dir(root) {
            for entry in rd.filter_map(Result::ok) {
                if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    if let Ok(n) = entry.file_name().into_string() { themes.push(n); }
                }
            }
        }
    }
    for t in THEMES { themes.push(t.to_string()); }
    themes.sort();
    themes.dedup();

    // Both directory-nesting conventions seen in the wild:
    //  - size-then-category   (hicolor / GNOME / Papirus), "WxH" sizes
    //  - category-then-size   (KDE Breeze / Oxygen), bare-number sizes
    let mut subpaths: Vec<Vec<&str>> = Vec::new();
    for size in SIZES {
        for cat in CATS { subpaths.push(vec![size, cat]); }
        subpaths.push(vec![size]);
    }
    for cat in CATS {
        for size in SIZES { subpaths.push(vec![cat, size]); }
    }

    for candidate in &candidates {
        // App-specific theme dir (e.g. Electron/Chromium's per-instance temp
        // icon dir) is always a flat directory, never themed/sized.
        if let Some(p) = app_theme_path {
            for ext in EXTS {
                let f = std::path::Path::new(p).join(format!("{candidate}.{ext}"));
                if f.exists() { return Some(f.to_string_lossy().into_owned()); }
            }
        }
        for root in &theme_roots {
            for theme in &themes {
                let theme_dir = root.join(theme);
                for combo in &subpaths {
                    let mut p = theme_dir.clone();
                    for part in combo { p = p.join(*part); }
                    for ext in EXTS {
                        let f = p.join(format!("{candidate}.{ext}"));
                        if f.exists() { return Some(f.to_string_lossy().into_owned()); }
                    }
                }
            }
            for ext in EXTS {
                let f = root.join(format!("{candidate}.{ext}"));
                if f.exists() { return Some(f.to_string_lossy().into_owned()); }
            }
        }
        for ext in EXTS {
            let p = format!("/usr/share/pixmaps/{candidate}.{ext}");
            if std::path::Path::new(&p).exists() { return Some(p); }
        }
    }

    // Last resort: a depth-bounded recursive search inside each theme
    // directory, for layouts that still don't match either convention above
    // (e.g. Oxygen's extra "base/" segment, or any theme we haven't seen).
    // Only reached once the fast guesses above have all failed, and the
    // result gets cached by the caller, so the cost is paid at most once per
    // never-before-seen icon name.
    for candidate in &candidates {
        for root in &theme_roots {
            for theme in &themes {
                if let Some(p) = find_icon_recursive(&root.join(theme), candidate, EXTS, 5) {
                    return Some(p);
                }
            }
        }
    }

    resolve_icon_path(name, name, config)
}

/// Depth-bounded recursive search for a file named `{candidate}.{ext}` (any of
/// `exts`) under `dir`. Checks files at the current level before descending,
/// so shallow matches are found quickly; `max_depth` bounds the cost (and
/// guards against any pathological symlink structure) for deeper ones.
fn find_icon_recursive(dir: &std::path::Path, candidate: &str, exts: &[&str], max_depth: u32) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            subdirs.push(path);
            continue;
        }
        if path.file_stem().and_then(|s| s.to_str()) == Some(candidate) {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                if exts.contains(&ext) {
                    return Some(path.to_string_lossy().into_owned());
                }
            }
        }
    }
    if max_depth == 0 { return None; }
    for sub in subdirs {
        if let Some(found) = find_icon_recursive(&sub, candidate, exts, max_depth - 1) {
            return Some(found);
        }
    }
    None
}

