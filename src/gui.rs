//! Launcher UI: state, layout, drawing and input handling.
//!
//! This is plain logic over `draw::Canvas` — it knows nothing about Wayland
//! (see `shell.rs`) which keeps it easy to render to a PNG and look at.
//! Coordinates are theme pixels; the canvas applies the output scale.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    app_launcher::resolve_icon_path,
    draw::{Canvas, Font, Image, Rect},
    icons::{resolve_tray_icon_name, IconManager},
    sni::{MenuItem, SniHost, ToggleType, TrayIcon, TrayStatus},
    theme::{Config, Rgba, Theme},
};

// ============================================================================
// AppInterface
// ============================================================================

pub trait AppInterface {
    fn update(&mut self);
    fn handle_input(&mut self, input: &str);
    fn should_quit(&self) -> bool;
    fn get_query(&self) -> String;
    fn get_search_results(&self) -> Vec<String>;
    fn get_time(&self) -> String;
    fn launch_app(&mut self, app_name: &str);
    fn get_icon_path(&self, app_name: &str) -> Option<String>;
    fn get_formatted_launch_options(&self, app_name: &str) -> String;
}

// ============================================================================
// Input types (toolkit independent)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key { Enter, Escape, Backspace, Delete, Left, Right, Home, End, Up, Down }

#[derive(Clone, Copy, Default, Debug)]
pub struct Mods { pub ctrl: bool, pub alt: bool }

pub enum KeyInput<'a> { Key(Key), Text(&'a str) }

/// Single-line text editor state (cursor is a byte index on a char boundary).
#[derive(Clone, Default)]
struct Field { text: String, cur: usize }

impl Field {
    fn new(text: String) -> Field { let cur = text.len(); Field { text, cur } }

    fn prev(&self, i: usize) -> usize { self.text[..i].char_indices().next_back().map_or(0, |(p, _)| p) }
    fn next(&self, i: usize) -> usize { self.text[i..].chars().next().map_or(i, |c| i + c.len_utf8()) }
    fn word_start(&self) -> usize {
        let t = &self.text[..self.cur];
        let t = t.trim_end();
        t.rfind(char::is_whitespace).map_or(0, |p| p + 1)
    }

    /// Apply a key; returns true if the text changed.
    fn key(&mut self, k: &KeyInput, m: Mods) -> bool {
        match k {
            KeyInput::Text(s) if m.ctrl => match *s {
                "a" => self.cur = 0,
                "e" => self.cur = self.text.len(),
                "u" => { self.text.drain(..self.cur); self.cur = 0; return true; }
                "k" => { self.text.truncate(self.cur); return true; }
                "w" => { let w = self.word_start(); self.text.drain(w..self.cur); self.cur = w; return true; }
                "b" => self.cur = self.prev(self.cur),
                "f" => self.cur = self.next(self.cur),
                _ => {}
            },
            KeyInput::Text(s) if !m.alt => {
                self.text.insert_str(self.cur, s);
                self.cur += s.len();
                return true;
            }
            KeyInput::Text(_) => {}
            KeyInput::Key(Key::Backspace) if m.ctrl => {
                let w = self.word_start(); self.text.drain(w..self.cur); self.cur = w; return true;
            }
            KeyInput::Key(Key::Backspace) => if self.cur > 0 {
                let p = self.prev(self.cur); self.text.drain(p..self.cur); self.cur = p; return true;
            },
            KeyInput::Key(Key::Delete) => if self.cur < self.text.len() {
                let n = self.next(self.cur); self.text.drain(self.cur..n); return true;
            },
            KeyInput::Key(Key::Left)  => self.cur = self.prev(self.cur),
            KeyInput::Key(Key::Right) => self.cur = self.next(self.cur),
            KeyInput::Key(Key::Home)  => self.cur = 0,
            KeyInput::Key(Key::End)   => self.cur = self.text.len(),
            _ => {}
        }
        false
    }
}

// ============================================================================
// Layout (parsed once from the theme)
// ============================================================================

#[derive(Clone, Copy)]
enum ElemKind { Settings, Icon, App }

struct BgImage { path: String, size_mode: String, opacity: f32 }

struct Section { name: &'static str, pos: Option<(f32, f32)>, size: Option<(f32, f32)> }

struct Layout {
    win:        (f32, f32),
    win_bg:     Rgba,
    bg_image:   Option<BgImage>,
    sections:   Vec<Section>,
    elem_order: Vec<ElemKind>,
    settings_w: f32, settings_h: f32, settings_ox: f32, settings_oy: f32,
    icon_w:     f32, icon_h:     f32,
    tray_w:     f32, tray_h:     f32,
    indicator:  Rgba,
    scaling:    f32,
}

impl Layout {
    fn build(theme: &Theme, config: &Config) -> Layout {
        let win = (
            theme.get_px("main-window", "width").unwrap_or(300.0),
            theme.get_px("main-window", "height").unwrap_or(200.0),
        );
        let win_bg = theme.get("main-window", "background-color")
            .and_then(|s| theme.parse_color(&s)).unwrap_or(Rgba::BLACK);
        let bg_image = theme.get("main-window", "background-image")
            .filter(|s| !s.is_empty())
            .and_then(|img| resolve_icon_path("main-window", &img, config))
            .map(|path| BgImage {
                size_mode: theme.get("main-window", "background-size").unwrap_or_else(|| "stretch".into()),
                opacity:   theme.get("main-window", "background-opacity").and_then(|s| s.parse().ok()).unwrap_or(1.0),
                path,
            });

        let mut raw: Vec<(&'static str, i32)> = vec![
            ("search-bar", theme.get_order("search-bar")),
            ("app-list",   theme.get_order("app-list")),
        ];
        if config.show_time            { raw.push(("time-display", theme.get_order("time-display"))); }
        if config.enable_power_options { raw.push(("power-button", theme.get_order("power-button"))); }
        if config.enable_system_tray   { raw.push(("tray-icon",    theme.get_order("tray-icon"))); }
        raw.sort_by_key(|(_, o)| *o);
        let sections = raw.into_iter().map(|(name, _)| Section {
            pos:  theme.get_position(name),
            size: theme.get_px(name, "width").zip(theme.get_px(name, "height")),
            name,
        }).collect();

        let mut elems: Vec<(i32, ElemKind)> = vec![
            (theme.get("settings-button", "order").and_then(|s| s.parse().ok()).unwrap_or(0), ElemKind::Settings),
            (theme.get("app-icon",        "order").and_then(|s| s.parse().ok()).unwrap_or(1), ElemKind::Icon),
            (theme.get("app-button",      "order").and_then(|s| s.parse().ok()).unwrap_or(2), ElemKind::App),
        ];
        elems.sort_by_key(|(o, _)| *o);

        Layout {
            win, win_bg, bg_image, sections,
            elem_order:  elems.into_iter().map(|(_, k)| k).collect(),
            settings_w:  theme.get_px("settings-button", "width").unwrap_or(22.0),
            settings_h:  theme.get_px("settings-button", "height").unwrap_or(22.0),
            settings_ox: theme.get_px("settings-button", "offset-x").unwrap_or(0.0),
            settings_oy: theme.get_px("settings-button", "offset-y").unwrap_or(0.0),
            icon_w:      theme.get_px("app-icon", "width").unwrap_or(22.0),
            icon_h:      theme.get_px("app-icon", "height").unwrap_or(22.0),
            tray_w:      theme.get_px("tray-icon", "width").unwrap_or(win.0 - 24.0),
            tray_h:      theme.get_px("tray-icon", "height").unwrap_or(18.0),
            indicator:   theme.get("tray-icon", "indicator-color")
                              .and_then(|s| theme.parse_color(&s)).unwrap_or(Rgba::rgb(94, 206, 135)),
            scaling:     theme.get("env-input", "scaling").and_then(|s| s.parse().ok()).unwrap_or(1.0),
        }
    }
}

// ============================================================================
// UI state
// ============================================================================

/// What a clickable region does; indices refer to the frame that produced them.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit { Search, App(usize), Gear(usize), Power(u8), Tray(usize), MenuRow(usize), EnvField, EnvSave, EnvCancel }

enum Mode {
    Main,
    /// Launch-options editor for one app.
    Env { app: String, field: Field },
    /// DBusMenu of one tray item, drawn over the whole window.
    Menu { id: String, scroll: f32, open: HashSet<i32> },
}

#[derive(Clone)]
struct MenuRowInfo { id: i32, submenu: bool, enabled: bool }

pub struct Ui {
    app:     Box<dyn AppInterface>,
    theme:   Arc<Theme>,
    config:  Config,
    layout:  Layout,
    font:    Option<Font>,
    icons:   IconManager,
    sni:     Option<SniHost>,

    mode:    Mode,
    query:   Field,
    mouse:   Option<(f32, f32)>,
    hits:    Vec<(Rect, Hit)>,
    hover:   Option<Hit>,

    row_names:   Vec<String>,
    tray_snap:   Vec<TrayIcon>,
    menu_rows:   Vec<MenuRowInfo>,
    icon_paths:  HashMap<String, Option<String>>,
    tray_images: HashMap<String, (u32, Rc<Image>)>,
    tray_names:  HashMap<String, (Option<String>, Instant)>,
    tooltip:     Option<(String, Rect)>,

    marquee:     Option<(String, Instant)>,
    animating:   bool,
    cached_time: String,
    last_time:   Instant,
    last_results: Vec<String>,
    pub dirty:   bool,
}

impl Ui {
    pub fn new(app: Box<dyn AppInterface>, theme: Arc<Theme>) -> Ui {
        let config = theme.get_config();
        let layout = Layout::build(&theme, &config);
        let font   = Font::load(&config.font);
        if font.is_none() { eprintln!("tusk: no usable font found (set `font: \"/path/to/font.ttf\";` in .config)"); }
        let sni    = if config.enable_system_tray { SniHost::new(&config) } else { None };
        let cached_time = app.get_time();
        Ui {
            icons: IconManager::new(config.icon_cache_dir.clone()),
            query: Field::new(app.get_query()),
            app, theme, config, layout, font, sni,
            mode: Mode::Main, mouse: None, hits: Vec::new(), hover: None,
            row_names: Vec::new(), tray_snap: Vec::new(), menu_rows: Vec::new(),
            icon_paths: HashMap::new(), tray_images: HashMap::new(), tray_names: HashMap::new(),
            tooltip: None, marquee: None, animating: false,
            cached_time, last_time: Instant::now(), last_results: Vec::new(), dirty: true,
        }
    }

    /// Window size in theme pixels (before output scale).
    pub fn size(&self) -> (f32, f32) { self.layout.win }
    /// Extra multiplier from `env-input { scaling }`.
    pub fn theme_scaling(&self) -> f32 { self.layout.scaling }
    pub fn should_quit(&self) -> bool { self.app.should_quit() }

    // ── frame pacing ─────────────────────────────────────────────────────────

    /// Called by the shell's timer. Returns when it wants to be called next.
    pub fn tick(&mut self) -> Duration {
        self.app.update();
        if self.config.show_time && self.last_time.elapsed() >= Duration::from_secs(1) {
            self.cached_time = self.app.get_time();
            self.last_time   = Instant::now();
            self.dirty = true;
        }
        // The background app scan lands asynchronously; redraw if results moved.
        let results = self.app.get_search_results();
        if results != self.last_results { self.last_results = results; self.dirty = true; }
        if self.animating { self.dirty = true; Duration::from_millis(16) } else { Duration::from_millis(200) }
    }

    // ── small helpers ────────────────────────────────────────────────────────

    fn tw(&self, s: &str, size: f32) -> f32 {
        self.font.as_ref().map_or(s.chars().count() as f32 * size * 0.55, |f| f.width(s, size))
    }
    fn lh(&self, size: f32) -> f32 { self.font.as_ref().map_or(size * 1.2, |f| f.line_h(size)) }
    fn text(&self, cv: &mut Canvas, s: &str, x: f32, cy: f32, size: f32, c: Rgba) {
        if let Some(f) = &self.font { f.draw(cv, s, x, cy, size, c); }
    }
    fn hovering(&self, r: Rect) -> bool { self.mouse.map_or(false, |(x, y)| r.contains(x, y)) }
    fn font_size(&self, class: &str, default: f32) -> f32 { self.theme.get_px(class, "font-size").unwrap_or(default) }
    fn color(&self, class: &str, hovered: bool, default: Rgba) -> Rgba {
        self.theme.get_text_color(class, hovered).unwrap_or(default)
    }
    fn add_hit(&mut self, r: Rect, h: Hit) { self.hits.push((r, h)); }

    /// Filled themed button background + hover colour; returns whether hovered.
    fn button_bg(&self, cv: &mut Canvas, class: &str, r: Rect, hovered: bool) {
        let (base, hover, rad) = self.theme.get_frame_props(class, Rgba::TRANSPARENT);
        cv.fill_rrect(r, rad, if hovered { hover.unwrap_or(base) } else { base });
    }

    // ── rendering ────────────────────────────────────────────────────────────

    pub fn render(&mut self, cv: &mut Canvas) {
        self.dirty = false;
        self.animating = false;
        self.hits.clear();
        self.tooltip = None;
        cv.reset_clip();
        cv.clear();
        self.draw_window_bg(cv);

        match &self.mode {
            Mode::Main => self.draw_main(cv),
            Mode::Env { .. } => self.draw_env(cv),
            Mode::Menu { .. } => self.draw_menu(cv),
        }
        if let Some((tip, anchor)) = self.tooltip.take() { self.draw_tooltip(cv, &tip, anchor); }
        self.hover = self.mouse.and_then(|(x, y)| self.hit_at(x, y));
    }

    fn draw_window_bg(&mut self, cv: &mut Canvas) {
        let (w, h) = self.layout.win;
        let rect = Rect::new(0.0, 0.0, w, h);
        let mut drawn = false;
        if let Some(bgi) = self.layout.bg_image.as_ref().map(|b| (b.path.clone(), b.size_mode.clone(), b.opacity)) {
            let img = self.icons.get(&bgi.0);
            let (iw, ih) = (img.w as f32, img.h as f32);
            let full = (0.0, 0.0, 1.0, 1.0);
            let (dst, uv) = match bgi.1.as_str() {
                "fit" => {
                    let k = (w / iw).min(h / ih);
                    let (nw, nh) = (iw * k, ih * k);
                    (Rect::new((w - nw) * 0.5, (h - nh) * 0.5, nw, nh), full)
                }
                "fill" => {
                    let k = (w / iw).max(h / ih);
                    let (nw, nh) = (iw * k, ih * k);
                    let (ox, oy) = ((nw - w) * 0.5 / nw, (nh - h) * 0.5 / nh);
                    (rect, (ox, oy, 1.0 - ox, 1.0 - oy))
                }
                _ => (rect, full),
            };
            cv.image(&img, dst, uv, bgi.2);
            drawn = true;
        }
        if !drawn { cv.fill_rrect(rect, 0.0, self.layout.win_bg); }
    }

    fn draw_main(&mut self, cv: &mut Canvas) {
        let theme = Arc::clone(&self.theme);
        let win_w = self.layout.win.0;
        let mut next_y = 10.0;
        let names: Vec<&'static str> = self.layout.sections.iter().map(|s| s.name).collect();
        for (i, name) in names.into_iter().enumerate() {
            let (pos, size) = (self.layout.sections[i].pos, self.layout.sections[i].size);
            let (dw, dh) = match name {
                "search-bar"   => (win_w - 24.0, 26.0),
                "app-list"     => (win_w - 24.0, 130.0),
                "time-display" => (win_w - 24.0, 16.0),
                "power-button" => (win_w - 24.0, 20.0),
                _              => (self.layout.tray_w, self.layout.tray_h),
            };
            let (w, h) = size.unwrap_or((dw, dh));
            let (x, y) = pos.unwrap_or((12.0, next_y));
            let r = Rect::new(x, y, w, h);
            next_y = y + h + 4.0;
            match name {
                "search-bar"   => self.draw_search(cv, r),
                "app-list"     => self.draw_app_list(cv, r),
                "time-display" => self.draw_time(cv, r),
                "power-button" => self.draw_power(cv, r),
                "tray-icon"    => self.draw_tray(cv, r),
                _ => {}
            }
        }
        let _ = theme;
    }

    fn draw_search(&mut self, cv: &mut Canvas, r: Rect) {
        // The bar hugs its text line (like a text field), not the full section.
        let lh = self.lh(self.font_size("search-bar", 13.0));
        let r = Rect::new(r.x, r.y, r.w, r.h.min(lh + 6.0));
        let hov = self.hovering(r);
        self.button_bg(cv, "search-bar", r, hov);
        self.add_hit(r, Hit::Search);

        let size = self.font_size("search-bar", 13.0);
        let tc   = self.color("search-bar", hov, Rgba::WHITE);
        let inner = Rect::new(r.x + 6.0, r.y, r.w - 12.0, r.h);
        let text = self.query.text.clone();
        let caret_x = self.tw(&text[..self.query.cur], size);
        let off = (caret_x - inner.w + 2.0).max(0.0);
        cv.set_clip(inner);
        if text.is_empty() {
            self.text(cv, "Search...", inner.x, r.cy(), size, tc.fade(0.4));
        } else {
            self.text(cv, &text, inner.x - off, r.cy(), size, tc);
        }
        if matches!(self.mode, Mode::Main) {
            let lh = self.lh(size);
            cv.fill_rrect(Rect::new(inner.x - off + caret_x, r.cy() - lh * 0.5, 1.0, lh), 0.0, tc);
        }
        cv.reset_clip();
    }

    fn draw_app_list(&mut self, cv: &mut Canvas, rect: Rect) {
        let (bg, _, rad) = self.theme.get_frame_props("app-list", Rgba::TRANSPARENT);
        if bg.a > 0 { cv.fill_rrect(rect, rad, bg); }

        let names: Vec<String> = if self.query.text.trim().is_empty() && !self.config.enable_recent_apps {
            Vec::new()
        } else {
            self.app.get_search_results().into_iter().take(self.config.max_search_results).collect()
        };
        self.row_names = names.clone();

        let fsize = self.font_size("app-button", 13.0);
        let line  = self.lh(fsize);
        let mut row_h = line + 5.0;
        if self.config.show_settings_button { row_h = row_h.max(self.layout.settings_h); }
        if self.config.enable_icons         { row_h = row_h.max(self.layout.icon_h); }

        cv.set_clip(rect);
        let mut y = rect.y;
        for (i, name) in names.iter().enumerate() {
            if y + row_h > rect.bottom() + 0.5 { break; }
            let mut x = rect.x;
            for kind in self.layout.elem_order.clone() {
                match kind {
                    ElemKind::Settings if self.config.show_settings_button => {
                        let (sw, sh) = (self.layout.settings_w, self.layout.settings_h);
                        let slot = Rect::new(x, y + (row_h - sh) * 0.5, sw, sh);
                        x += sw;
                        let color = self.color("settings-button", self.hovering(slot), Rgba::rgb(64, 64, 64));
                        let (cx, cy) = (slot.cx() + self.layout.settings_ox, slot.cy() + self.layout.settings_oy);
                        let gsize = self.font_size("settings-button", 14.0);
                        if self.font.as_ref().map_or(false, |f| f.has('⚙')) {
                            let w = self.tw("⚙", gsize);
                            self.text(cv, "⚙", cx - w * 0.5, cy, gsize, color);
                        } else {
                            // Font has no gear glyph: draw a toothed ring.
                            let d = gsize * 0.62;
                            cv.stroke_rrect(Rect::new(cx - d * 0.5, cy - d * 0.5, d, d), d * 0.5, d * 0.2, color);
                            for k in 0..8 {
                                let a = k as f32 * std::f32::consts::FRAC_PI_4;
                                let (ux, uy) = (a.cos(), a.sin());
                                let (px, py) = (-uy, ux);
                                let (r0, r1, hw) = (d * 0.42, d * 0.68, d * 0.11);
                                let p = |r: f32, w: f32| (cx + ux * r + px * w, cy + uy * r + py * w);
                                cv.fill_tri([p(r0, -hw), p(r0, hw), p(r1, hw)], color);
                                cv.fill_tri([p(r0, -hw), p(r1, hw), p(r1, -hw)], color);
                            }
                        }
                        self.add_hit(slot, Hit::Gear(i));
                    }
                    ElemKind::Icon if self.config.enable_icons => {
                        let slot = Rect::new(x, y + (row_h - self.layout.icon_h) * 0.5, self.layout.icon_w, self.layout.icon_h);
                        x += self.layout.icon_w;
                        let path = self.icon_paths.entry(name.clone())
                            .or_insert_with(|| self.app.get_icon_path(name)).clone();
                        if let Some(p) = path {
                            let img = self.icons.get(&p);
                            cv.image(&img, slot, (0.0, 0.0, 1.0, 1.0), 1.0);
                        }
                    }
                    ElemKind::App => {
                        let avail = (rect.right() - x).max(0.0);
                        let cell  = Rect::new(x, y, avail, row_h);
                        self.draw_app_button(cv, cell, name, fsize, line, i);
                    }
                    _ => {}
                }
            }
            y += row_h + 4.0;
        }
        cv.reset_clip();
    }

    fn draw_app_button(&mut self, cv: &mut Canvas, cell: Rect, name: &str, fsize: f32, line: f32, idx: usize) {
        const PADX: f32 = 4.0;
        let hov  = self.hovering(cell);
        let full = self.tw(name, fsize);
        let text_w = (cell.w - PADX * 2.0).max(0.0);
        let overflow = full > text_w;
        let tc = self.color("app-button", hov, Rgba::WHITE);

        // Background hugs the text unless it overflows.
        let bg_w = if overflow { cell.w } else { (full + PADX * 2.0).min(cell.w) };
        let bg = Rect::new(cell.x, cell.cy() - (line + 5.0) * 0.5, bg_w, line + 5.0);
        self.button_bg(cv, "app-button", bg, hov);

        if overflow && hov {
            // Marquee: scroll the full label, pause briefly at the start, loop.
            let start = match &self.marquee {
                Some((n, t)) if n == name => *t,
                _ => { let t = Instant::now(); self.marquee = Some((name.to_string(), t)); t }
            };
            let max_scroll = full - text_w + 20.0;
            let period = (max_scroll + 20.0) / 72.0;
            let off = (-20.0 + (start.elapsed().as_secs_f32() % period) * 72.0).max(0.0).min(max_scroll);
            cv.set_clip(Rect::new(cell.x + PADX, cell.y, text_w, cell.h));
            self.text(cv, name, cell.x + PADX - off, cell.cy(), fsize, tc);
            cv.set_clip(cell);
            self.animating = true;
        } else {
            if self.marquee.as_ref().map_or(false, |(n, _)| n == name) { self.marquee = None; }
            let shown = if overflow {
                self.font.as_ref().map_or(name.to_string(), |f| f.truncate(name, fsize, text_w))
            } else { name.to_string() };
            self.text(cv, &shown, cell.x + PADX, cell.cy(), fsize, tc);
        }
        self.add_hit(cell, Hit::App(idx));
    }

    fn draw_time(&mut self, cv: &mut Canvas, r: Rect) {
        let size = self.font_size("time-display", 13.0);
        let tc   = self.color("time-display", false, Rgba::rgb(160, 160, 170));
        let (bg, _, rad) = self.theme.get_frame_props("time-display", Rgba::TRANSPARENT);
        if bg.a > 0 { cv.fill_rrect(r, rad, bg); }
        let w = self.tw(&self.cached_time, size);
        let x = match self.theme.get("time-display", "text-align").as_deref() {
            Some("center") => r.x + (r.w - w) * 0.5,
            Some("right")  => r.right() - w,
            _              => r.x,
        };
        let t = self.cached_time.clone();
        self.text(cv, &t, x, r.cy(), size, tc);
    }

    fn draw_power(&mut self, cv: &mut Canvas, r: Rect) {
        const LABELS: [&str; 3] = ["Power", "Restart", "Logout"];
        let size = self.font_size("power-button", 13.0);
        let bh   = (self.lh(size) + 5.0).min(r.h);
        let total: f32 = LABELS.iter().map(|l| self.tw(l, size) + 12.0).sum::<f32>() + 16.0;
        let mut x = r.x + ((r.w - total) * 0.5).max(0.0);
        for (i, label) in LABELS.iter().enumerate() {
            let w = self.tw(label, size);
            let b = Rect::new(x, r.cy() - bh * 0.5, w + 12.0, bh);
            x += b.w + 8.0;
            let hov = self.hovering(b);
            self.button_bg(cv, "power-button", b, hov);
            let tc = self.color("power-button", hov, Rgba::WHITE);
            self.text(cv, label, b.x + 6.0, b.cy(), size, tc);
            self.add_hit(b, Hit::Power(i as u8));
        }
    }

    // ── tray strip ───────────────────────────────────────────────────────────

    fn tray_icon_image(&mut self, icon: &TrayIcon) -> Option<Rc<Image>> {
        // NeedsAttention uses the attention variant when the item provides one.
        let attn = icon.status == TrayStatus::NeedsAttention
            && (!icon.attention_icon_rgba.is_empty() || icon.attention_icon_name.is_some());
        let (rgba, w, h, name) = if attn {
            (&icon.attention_icon_rgba, icon.attention_icon_w, icon.attention_icon_h, &icon.attention_icon_name)
        } else {
            (&icon.icon_rgba, icon.icon_w, icon.icon_h, &icon.icon_name)
        };
        let key = if attn { format!("{}_attn", icon.id) } else { icon.id.clone() };

        if w > 0 && h > 0 && !rgba.is_empty() {
            // Rebuild only when the pixel data changed (tracked via icon_rev).
            if self.tray_images.get(&key).map_or(true, |(rev, _)| *rev != icon.icon_rev) {
                self.tray_images.insert(key.clone(), (icon.icon_rev, Rc::new(Image::from_rgba(rgba, w, h))));
            }
            return self.tray_images.get(&key).map(|(_, i)| Rc::clone(i));
        }

        let name = name.as_deref().filter(|s| !s.is_empty())?;
        let ck = format!("{}|{}", name, icon.icon_theme_path.as_deref().unwrap_or(""));
        // Misses expire: apps often write the icon file just after registering.
        let stale = self.tray_names.get(&ck)
            .map_or(true, |(r, t)| r.is_none() && t.elapsed() > Duration::from_secs(2));
        if stale {
            let found = resolve_tray_icon_name(name, icon.icon_theme_path.as_deref(), &self.config)
                .map(|p| if p.starts_with('/') {
                    std::fs::canonicalize(&p).map(|r| r.to_string_lossy().into_owned()).unwrap_or(p)
                } else { p });
            self.tray_names.insert(ck.clone(), (found, Instant::now()));
        }
        let path = self.tray_names.get(&ck).and_then(|(r, _)| r.clone())?;
        Some(self.icons.get(&path))
    }

    fn draw_tray(&mut self, cv: &mut Canvas, strip: Rect) {
        const ICON: f32 = 16.0;
        const GAP:  f32 = 3.0;
        let (bg, _, rad) = self.theme.get_frame_props("tray-icon", Rgba::TRANSPARENT);
        if bg.a > 0 { cv.fill_rrect(strip, rad, bg); }

        // Every discovered item is shown regardless of Status: many real apps
        // report "Passive" permanently while expecting to be visible.
        let icons: Vec<TrayIcon> = self.sni.as_ref()
            .and_then(|h| h.items.lock().ok())
            .map(|g| g.iter().cloned().collect())
            .unwrap_or_default();
        self.tray_snap = icons.clone();

        if icons.is_empty() {
            cv.fill_circle(strip.x + GAP + 3.0, strip.cy(), 3.0, self.layout.indicator);
            return;
        }

        let mut x = strip.x + GAP;
        for (i, icon) in icons.iter().enumerate() {
            let slot = Rect::new(x, strip.cy() - ICON * 0.5, ICON, ICON);
            x += ICON + GAP;
            match self.tray_icon_image(icon) {
                Some(img) => cv.image(&img, slot, (0.0, 0.0, 1.0, 1.0), 1.0),
                None      => cv.fill_circle(slot.cx(), slot.cy(), ICON * 0.4, self.layout.indicator),
            }
            if self.hovering(slot) {
                cv.stroke_rrect(slot, 2.0, 1.0, Rgba::new(255, 255, 255, 100));
                if !icon.tooltip_title.is_empty() { self.tooltip = Some((icon.tooltip_title.clone(), slot)); }
            }
            self.add_hit(slot, Hit::Tray(i));
        }
    }

    fn draw_tooltip(&self, cv: &mut Canvas, tip: &str, anchor: Rect) {
        let size = 11.0;
        let (w, h) = (self.tw(tip, size) + 8.0, self.lh(size) + 4.0);
        let (ww, wh) = self.layout.win;
        let x = (anchor.x).min(ww - w - 2.0).max(2.0);
        let y = if anchor.y - h - 2.0 >= 2.0 { anchor.y - h - 2.0 } else { (anchor.bottom() + 2.0).min(wh - h - 2.0) };
        let r = Rect::new(x, y, w, h);
        cv.fill_rrect(r, 3.0, Rgba::new(20, 20, 28, 240));
        cv.stroke_rrect(r, 3.0, 1.0, Rgba::new(255, 255, 255, 50));
        self.text(cv, tip, x + 4.0, r.cy(), size, Rgba::rgb(235, 235, 245));
    }

    // ── tray menu overlay ────────────────────────────────────────────────────

    fn menu_colors(&self) -> (Rgba, Rgba, Rgba, f32) {
        let bg = self.theme.get("app-button", "background-color").and_then(|s| self.theme.parse_color(&s))
            .unwrap_or(Rgba::rgb(122, 162, 247));
        let hover = self.theme.get("app-button", "background-color-hover")
            .or_else(|| self.theme.get("app-button:hover", "background-color"))
            .and_then(|s| self.theme.parse_color(&s)).unwrap_or(bg);
        let tc = self.theme.get("app-button", "color").and_then(|s| self.theme.parse_color(&s)).unwrap_or(Rgba::WHITE);
        let rad = self.theme.get_px("app-button", "border-radius").unwrap_or(0.0);
        (bg, hover, tc, rad)
    }

    fn draw_menu(&mut self, cv: &mut Canvas) {
        let (id, scroll, open) = match &self.mode {
            Mode::Menu { id, scroll, open } => (id.clone(), *scroll, open.clone()),
            _ => return,
        };
        let (ww, wh) = self.layout.win;
        let size = self.font_size("app-button", 13.0);
        let (bg, hover, tc, rad) = self.menu_colors();

        // Live data first: the menu arrives asynchronously after right-click.
        let Some(icon) = self.sni.as_ref().and_then(|h| h.items.lock().ok()).and_then(|g| g.iter().find(|i| i.id == id).cloned())
            .or_else(|| self.tray_snap.iter().find(|i| i.id == id).cloned())
        else { self.mode = Mode::Main; self.dirty = true; return; };

        let area = Rect::new(8.0, 8.0, ww - 16.0, wh - 16.0);
        if !icon.menu_loaded {
            self.text(cv, "Loading…", area.x + 4.0, area.y + 10.0, size, tc.fade(0.7));
            return;
        }
        if icon.menu_items.is_empty() {
            self.text(cv, "No menu items", area.x + 4.0, area.y + 10.0, size, tc.fade(0.7));
            return;
        }

        // Flatten visible rows.
        struct Row<'a> { item: &'a MenuItem, depth: usize }
        fn flatten<'a>(items: &'a [MenuItem], open: &HashSet<i32>, depth: usize, out: &mut Vec<Row<'a>>) {
            for it in items {
                if !it.is_separator && it.label.is_empty() { continue; }
                out.push(Row { item: it, depth });
                if !it.children.is_empty() && open.contains(&it.id) { flatten(&it.children, open, depth + 1, out); }
            }
        }
        let mut rows = Vec::new();
        flatten(&icon.menu_items, &open, 0, &mut rows);

        let rh = self.lh(size) + 6.0;
        let heights: Vec<f32> = rows.iter().map(|r| if r.item.is_separator { 7.0 } else { rh + 2.0 }).collect();
        let total: f32 = heights.iter().sum();
        let max_scroll = (total - area.h).max(0.0);
        let scroll = scroll.clamp(0.0, max_scroll);
        if let Mode::Menu { scroll: s, .. } = &mut self.mode { *s = scroll; }

        self.menu_rows.clear();
        cv.set_clip(area);
        let mut y = area.y - scroll;
        for (row, h) in rows.iter().zip(heights) {
            let it = row.item;
            if it.is_separator {
                cv.fill_rrect(Rect::new(area.x, y + 3.0, area.w, 1.0), 0.0, tc.fade(0.25));
                y += h; continue;
            }
            let ind = row.depth as f32 * 10.0;
            let r = Rect::new(area.x + ind, y, area.w - ind, rh);
            y += h;
            if r.bottom() < area.y || r.y > area.bottom() { self.menu_rows.push(MenuRowInfo { id: it.id, submenu: !it.children.is_empty(), enabled: it.enabled }); continue; }
            let hov = self.hovering(r) && (it.enabled || !it.children.is_empty());
            cv.fill_rrect(r, rad, if hov { hover } else { bg });
            let c = if it.enabled || !it.children.is_empty() { tc } else { tc.fade(0.4) };
            let label_w = r.w - 22.0;
            let label = self.font.as_ref().map_or(it.label.clone(), |f| f.truncate(&it.label, size, label_w));
            self.text(cv, &label, r.x + 6.0, r.cy(), size, c);
            if !it.children.is_empty() {
                let (ax, ay) = (r.right() - 9.0, r.cy());
                if open.contains(&it.id) {
                    cv.fill_tri([(ax - 4.0, ay - 2.0), (ax + 4.0, ay - 2.0), (ax, ay + 3.0)], c);
                } else {
                    cv.fill_tri([(ax - 2.0, ay - 4.0), (ax - 2.0, ay + 4.0), (ax + 3.0, ay)], c);
                }
            } else if it.toggle_type != ToggleType::None && it.toggle_state == 1 {
                let (ax, ay) = (r.right() - 9.0, r.cy());
                if it.toggle_type == ToggleType::Radio { cv.fill_circle(ax, ay, 2.5, c); }
                else { cv.fill_rrect(Rect::new(ax - 3.0, ay - 3.0, 6.0, 6.0), 1.0, c); }
            }
            self.menu_rows.push(MenuRowInfo { id: it.id, submenu: !it.children.is_empty(), enabled: it.enabled });
            self.add_hit(r, Hit::MenuRow(self.menu_rows.len() - 1));
        }
        cv.reset_clip();
    }

    // ── launch-options editor ────────────────────────────────────────────────

    fn env_layout(&self) -> (Rect, Rect, Rect) {
        let w = self.layout.win.0;
        let field  = Rect::new(12.0, 34.0, w - 24.0, 26.0);
        let bw = (w - 24.0 - 6.0) * 0.5;
        (field, Rect::new(12.0, 70.0, bw, 22.0), Rect::new(12.0 + bw + 6.0, 70.0, bw, 22.0))
    }

    fn draw_env(&mut self, cv: &mut Canvas) {
        let (app, field) = match &self.mode { Mode::Env { app, field } => (app.clone(), field.clone()), _ => return };
        let size = self.font_size("env-input", 13.0);
        let (fr, save, cancel) = self.env_layout();
        let tc = self.color("env-input", false, Rgba::WHITE);

        let title = self.font.as_ref().map_or(app.clone(), |f| f.truncate(&app, size, fr.w));
        self.text(cv, &title, fr.x, 20.0, size, tc);

        self.button_bg(cv, "env-input", fr, false);
        let inner = Rect::new(fr.x + 6.0, fr.y, fr.w - 12.0, fr.h);
        let caret = self.tw(&field.text[..field.cur], size);
        let off = (caret - inner.w + 2.0).max(0.0);
        cv.set_clip(inner);
        if field.text.is_empty() {
            self.text(cv, "Enter env variables...", inner.x, fr.cy(), size, tc.fade(0.4));
        } else {
            self.text(cv, &field.text, inner.x - off, fr.cy(), size, tc);
        }
        let lh = self.lh(size);
        cv.fill_rrect(Rect::new(inner.x - off + caret, fr.cy() - lh * 0.5, 1.0, lh), 0.0, tc);
        cv.reset_clip();
        self.add_hit(fr, Hit::EnvField);

        for (r, label, hit) in [(save, "Save", Hit::EnvSave), (cancel, "Cancel", Hit::EnvCancel)] {
            let hov = self.hovering(r);
            self.button_bg(cv, "edit-button", r, hov);
            let c = self.color("edit-button", hov, Rgba::WHITE);
            let w = self.tw(label, size);
            self.text(cv, label, r.cx() - w * 0.5, r.cy(), size, c);
            self.add_hit(r, hit);
        }
    }

    // ── input ────────────────────────────────────────────────────────────────

    fn hit_at(&self, x: f32, y: f32) -> Option<Hit> {
        self.hits.iter().rev().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h)
    }

    pub fn pointer_motion(&mut self, x: f32, y: f32) {
        self.mouse = Some((x, y));
        // Re-render when the hovered target changes, or while a tooltip/marquee is live.
        let h = self.hit_at(x, y);
        if h != self.hover || self.tooltip.is_some() { self.dirty = true; }
    }

    /// True when (x,y) is empty window background (used to start a window drag).
    pub fn is_background(&self, x: f32, y: f32) -> bool {
        matches!(self.mode, Mode::Main | Mode::Env { .. }) && self.hit_at(x, y).is_none()
    }

    pub fn pointer_leave(&mut self) { self.mouse = None; self.hover = None; self.dirty = true; }

    pub fn pointer_button(&mut self, x: f32, y: f32, right: bool) {
        self.mouse = Some((x, y));
        self.dirty = true;
        let hit = self.hit_at(x, y);
        match (&self.mode, hit) {
            (Mode::Main, Some(h)) => self.click_main(h, right, x, y),
            (Mode::Main, None) => {}
            (Mode::Env { .. }, Some(Hit::EnvSave)) => self.save_env(),
            (Mode::Env { .. }, Some(Hit::EnvCancel)) => self.mode = Mode::Main,
            (Mode::Env { .. }, _) => {}
            (Mode::Menu { .. }, Some(Hit::MenuRow(i))) if !right => self.click_menu_row(i),
            (Mode::Menu { .. }, _) => self.mode = Mode::Main, // click elsewhere / right-click closes
        }
    }

    fn click_main(&mut self, hit: Hit, right: bool, x: f32, y: f32) {
        match hit {
            Hit::Search | Hit::EnvField | Hit::EnvSave | Hit::EnvCancel | Hit::MenuRow(_) => {}
            Hit::App(i) => if let Some(name) = self.row_names.get(i).cloned() {
                if right { self.open_env(name); } else { self.app.launch_app(&name); }
            },
            Hit::Gear(i) => if let Some(name) = self.row_names.get(i).cloned() { self.open_env(name); },
            Hit::Power(k) => self.app.handle_input(["P", "R", "L"][k as usize % 3]),
            Hit::Tray(i) => {
                let Some(icon) = self.tray_snap.get(i).cloned() else { return };
                let Some(host) = &self.sni else { return };
                if right {
                    if let Some(mp) = &icon.menu_path {
                        host.menu_about_to_show(&icon.bus_name, mp);
                        host.fetch_menu(&icon.bus_name, mp, &icon.id);
                        self.mode = Mode::Menu { id: icon.id.clone(), scroll: 0.0, open: HashSet::new() };
                    } else {
                        // No DBusMenu: ask the app to show its own context menu.
                        host.context_menu(&icon.bus_name, &icon.obj_path, x as i32, y as i32);
                    }
                } else if icon.item_is_menu {
                    host.context_menu(&icon.bus_name, &icon.obj_path, x as i32, y as i32);
                } else {
                    host.activate(&icon.bus_name, &icon.obj_path);
                }
            }
        }
    }

    fn click_menu_row(&mut self, i: usize) {
        let Some(row) = self.menu_rows.get(i).cloned() else { return };
        let Mode::Menu { id, open, .. } = &mut self.mode else { return };
        if row.submenu {
            if !open.remove(&row.id) { open.insert(row.id); }
            return;
        }
        if !row.enabled { return; }
        let id = id.clone();
        if let Some(icon) = self.tray_snap.iter().find(|t| t.id == id) {
            if let (Some(host), Some(mp)) = (&self.sni, &icon.menu_path) { host.menu_event(&icon.bus_name, mp, row.id); }
        }
        self.mode = Mode::Main;
    }

    fn open_env(&mut self, app: String) {
        let opts = self.app.get_formatted_launch_options(&app);
        self.mode = Mode::Env { app, field: Field::new(opts) };
    }

    fn save_env(&mut self) {
        if let Mode::Env { app, field } = &self.mode {
            let msg = format!("LAUNCH_OPTIONS:{}:{}", app, field.text);
            self.app.handle_input(&msg);
            self.query = Field::new(self.app.get_query());
        }
        self.mode = Mode::Main;
    }

    /// Wheel: `dy` > 0 scrolls down. `discrete` = whole wheel notches, if known.
    pub fn scroll(&mut self, dx: f32, dy: f32, discrete: (i32, i32)) {
        self.dirty = true;
        if let Mode::Menu { scroll, .. } = &mut self.mode { *scroll += dy * 1.0; return; }
        if !matches!(self.mode, Mode::Main) { return; }
        let Some((x, y)) = self.mouse else { return };
        if let Some(Hit::Tray(i)) = self.hit_at(x, y) {
            if let (Some(icon), Some(host)) = (self.tray_snap.get(i), &self.sni) {
                // Qt convention: 120 per notch, positive = up.
                let steps = |d: i32, a: f32| if d != 0 { d } else if a.abs() > 0.5 { a.signum() as i32 } else { 0 };
                let (v, h) = (steps(discrete.1, dy), steps(discrete.0, dx));
                if v != 0 { host.scroll(&icon.bus_name, &icon.obj_path, -v * 120, "vertical"); }
                if h != 0 { host.scroll(&icon.bus_name, &icon.obj_path, -h * 120, "horizontal"); }
            }
        }
    }

    pub fn key(&mut self, k: KeyInput, m: Mods) {
        self.dirty = true;
        match &mut self.mode {
            Mode::Main => match k {
                KeyInput::Key(Key::Escape) => self.app.handle_input("ESC"),
                KeyInput::Key(Key::Enter)  => self.app.handle_input("ENTER"),
                _ => if self.query.key(&k, m) {
                    let q = self.query.text.clone();
                    if !q.starts_with("LAUNCH_OPTIONS:") { self.app.handle_input(&q); }
                },
            },
            Mode::Env { field, .. } => match k {
                KeyInput::Key(Key::Escape) => self.mode = Mode::Main,
                KeyInput::Key(Key::Enter)  => self.save_env(),
                _ => { field.key(&k, m); }
            },
            Mode::Menu { scroll, .. } => match k {
                KeyInput::Key(Key::Escape) => self.mode = Mode::Main,
                KeyInput::Key(Key::Down)   => *scroll += 20.0,
                KeyInput::Key(Key::Up)     => *scroll -= 20.0,
                _ => {}
            },
        }
        self.app.update();
    }
}
