//! Config + CSS-like theme parsing. No toolkit types: colours are plain `Rgba`.

use std::{
    collections::HashMap,
    error::Error,
    fs::{read_to_string, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::Arc,
};
use serde::{Deserialize, Serialize};

/// Straight (non-premultiplied) 8-bit RGBA.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rgba { pub r: u8, pub g: u8, pub b: u8, pub a: u8 }

impl Rgba {
    pub const TRANSPARENT: Rgba = Rgba { r: 0, g: 0, b: 0, a: 0 };
    pub const BLACK:       Rgba = Rgba { r: 0, g: 0, b: 0, a: 255 };
    pub const WHITE:       Rgba = Rgba { r: 255, g: 255, b: 255, a: 255 };
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Rgba { Rgba { r, g, b, a } }
    pub const fn rgb(r: u8, g: u8, b: u8) -> Rgba { Rgba { r, g, b, a: 255 } }
    /// Same colour, alpha scaled by `k` (0..1).
    pub fn fade(self, k: f32) -> Rgba { Rgba { a: (self.a as f32 * k.clamp(0.0, 1.0)) as u8, ..self } }
}

/// Local wall-clock time — replaces `time::OffsetDateTime` with zero extra deps.
/// Populated via `libc::localtime_r`, which is always available on Linux
/// (libc is already a transitive dep via zbus → nix → libc).
pub struct LocalTime {
    pub year:  i32,
    pub month: u8,   // 1–12
    pub day:   u8,
    pub hour:  u8,
    pub min:   u8,
    pub sec:   u8,
}

impl LocalTime {
    pub fn now() -> Self {
        #[cfg(unix)]
        unsafe {
            let mut t: libc::time_t = 0;
            libc::time(&mut t);
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            Self {
                year:  (tm.tm_year + 1900),
                month: (tm.tm_mon + 1) as u8,
                day:   tm.tm_mday as u8,
                hour:  tm.tm_hour as u8,
                min:   tm.tm_min as u8,
                sec:   tm.tm_sec as u8,
            }
        }
        #[cfg(not(unix))]
        Self { year: 2024, month: 1, day: 1, hour: 0, min: 0, sec: 0 }
    }
}

const DEFAULT_THEME: &str = r#"
/* ═══════════════════════════════════════════════════════
   Tusk Launcher — Default Theme
   Define your palette here; reference it with var(--name).
   Hover states use standard :selector:hover { } blocks.
   ═══════════════════════════════════════════════════════ */

:root {
    --bg-base:     rgba(12,  12,  18,  0.96);
    --bg-raised:   rgba(36,  36,  52,  1);
    --bg-hover:    rgba(52,  52,  74,  1);
    --accent:      rgba(110, 90,  220, 1);
    --accent-hi:   rgba(135, 115, 245, 1);
    --text:        rgba(218, 216, 232, 1);
    --text-bright: rgba(235, 233, 250, 1);
    --text-dim:    rgba(120, 118, 140, 1);
    --green:       rgba(72,  210, 140, 1);
    --transparent: rgba(0,   0,   0,   0);
}

/* Main Window
 * Layout (px):
 *   search-bar  top:10  h:26  → ends:36
 *   app-list    top:40  h:130 → ends:170
 *   tray-icon   top:174 h:18  → ends:192
 *   time/vol    top:196 h:16  → ends:212
 *   power       top:216 h:20  → ends:236  */
.main-window {
    background-color: var(--bg-base);
    width: 220px;
    height: 242px;
    background-image: url("");
    background-size: stretch;
    background-opacity: 1.0;
}

/* Search Bar */
.search-bar {
    position: absolute;
    left: 12px;
    top: 10px;
    width: 196px;
    height: 26px;
    background-color: var(--bg-raised);
    border-radius: 8px;
    color: var(--text);
    padding: 0px;
    font-size: 12px;
}
.search-bar:hover {
    background-color: rgba(48, 48, 68, 1);
}

/* App List Container */
.app-list {
    position: absolute;
    left: 12px;
    top: 40px;
    width: 196px;
    height: 130px;
    background-color: var(--transparent);
    padding: 0px;
    border-radius: 0px;
}

/* App Button */
.app-button {
    background-color: var(--bg-raised);
    color: var(--text);
    border-radius: 6px;
    padding: 0px;
    font-size: 12px;
    order: 2;
}
.app-button:hover {
    background-color: var(--bg-hover);
    color: var(--text-bright);
}

/* App Icon */
.app-icon {
    width: 16px;
    height: 16px;
    order: 1;
}

/* Settings Gear */
.settings-button {
    width: 20px;
    height: 20px;
    color: var(--text-dim);
    font-size: 14px;
    offset-x: 10px;
    offset-y: -2px;
    order: 0;
}
.settings-button:hover {
    color: var(--accent-hi);
}

/* System Tray Strip */
.tray-icon {
    position: absolute;
    left: 12px;
    top: 174px;
    width: 196px;
    height: 18px;
    background-color: var(--transparent);
    color: var(--text);
    indicator-color: var(--green);
    font-size: 10px;
    border-radius: 0px;
    text-align: left;
}

/* Clock */
.time-display {
    position: absolute;
    left: 12px;
    top: 196px;
    width: 196px;
    height: 16px;
    background-color: var(--transparent);
    color: var(--text-dim);
    text-align: center;
}

/* Power / Restart / Logout Buttons */
.power-button {
    position: absolute;
    left: 12px;
    top: 216px;
    width: 196px;
    height: 20px;
    background-color: var(--bg-raised);
    color: var(--text);
    border-radius: 6px;
    padding: 0px;
}
.power-button:hover {
    background-color: var(--bg-hover);
    color: var(--text-bright);
}

/* Edit / Save / Cancel (env-vars popup) */
.edit-button {
    background-color: var(--accent);
    color: var(--text);
    border-radius: 6px;
    padding: 0px;
    font-size: 12px;
}
.edit-button:hover {
    background-color: var(--accent-hi);
    color: white;
}

/* Env-Vars Input Field */
.env-input {
    background-color: var(--bg-raised);
    color: var(--text);
    padding: 0px;
    font-size: 12px;
    border-radius: 6px;
    width: 200px;
    height: 60px;
    scaling: 1.0;
}

/* Configuration */
.config {
    enable-recent-apps: true;
    max-search-results: 5;
    enable-power-options: true;
    show-time: true;
    time-format: "%I:%M %p";
    time-order: MdyHms; /* Options: MdyHms, YmdHms, DmyHms */
    power-commands: "systemctl poweroff, loginctl poweroff, poweroff, halt";
    restart-commands: "systemctl reboot, loginctl reboot, reboot";
    logout-commands: "loginctl terminate-session $XDG_SESSION_ID, hyprctl dispatch exit, swaymsg exit, gnome-session-quit --logout --no-prompt, qdbus org.kde.ksmserver /KSMServer logout 0 0 0";
    enable-icons: true;
    show-settings-button: true;
    enable-system-tray: true;
    /* font: "/usr/share/fonts/TTF/DejaVuSans.ttf";  (default: auto-detect) */
}
"#;

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    pub enable_recent_apps: bool,
    pub max_search_results: usize,
    pub enable_power_options: bool,
    pub show_time: bool,
    pub time_format: String,
    pub time_order: TimeOrder,
    pub power_commands: Vec<String>,
    pub restart_commands: Vec<String>,
    pub logout_commands: Vec<String>,
    pub enable_icons: bool,
    pub icon_cache_dir: PathBuf,
    pub show_settings_button: bool,
    pub enable_system_tray: bool,
    /// Path to a .ttf/.otf font; empty = pick a system font automatically.
    pub font: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub enum TimeOrder { MdyHms, YmdHms, DmyHms, }

impl Default for Config {
    fn default() -> Self {
        let icon_cache_dir = crate::paths::config_home().join("tusk-launcher/icons");
        Self {
            enable_recent_apps: true,
            max_search_results: 5,
            enable_power_options: true,
            show_time: true,
            time_format: "%I:%M %p".to_string(),
            time_order: TimeOrder::MdyHms,
            power_commands: vec!["systemctl poweroff".into(), "loginctl poweroff".into(), "poweroff".into(), "halt".into()],
            restart_commands: vec!["systemctl reboot".into(), "loginctl reboot".into(), "reboot".into()],
            logout_commands: vec![
                "loginctl terminate-session $XDG_SESSION_ID".into(),
                "hyprctl dispatch exit".into(), "swaymsg exit".into(),
                "gnome-session-quit --logout --no-prompt".into(),
                "qdbus org.kde.ksmserver /KSMServer logout 0 0 0".into(),
            ],
            enable_icons: true,
            icon_cache_dir,
            show_settings_button: true,
            enable_system_tray: false,
            font: String::new(),
        }
    }
}

pub fn format_datetime(t: &LocalTime, config: &Config) -> String {
    let date_str = match config.time_order {
        TimeOrder::MdyHms => format!("{:02}/{:02}/{}", t.month, t.day, t.year),
        TimeOrder::YmdHms => format!("{}/{:02}/{:02}", t.year, t.month, t.day),
        TimeOrder::DmyHms => format!("{:02}/{:02}/{}", t.day, t.month, t.year),
    };
    let time_str = format_time_fields(t.hour, t.min, t.sec, &config.time_format);
    format!("{} {}", time_str, date_str)
}

fn format_time_fields(hour: u8, min: u8, sec: u8, fmt: &str) -> String {
    fmt
        .replace("%I", &format!("{:02}", if hour % 12 == 0 { 12 } else { hour % 12 }))
        .replace("%H", &format!("{:02}", hour))
        .replace("%M", &format!("{:02}", min))
        .replace("%S", &format!("{:02}", sec))
        .replace("%p", if hour < 12 { "AM" } else { "PM" })
        .replace("%P", if hour < 12 { "am" } else { "pm" })
}

// ============================================================================
// Theme
// ============================================================================

/// Strip `/* ... */` block comments from CSS source.
fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut chars = css.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '*' && chars.peek() == Some(&'/') { chars.next(); break; }
            }
        } else { out.push(c); }
    }
    out
}

/// Normalise property names — accept common aliases so old themes written
/// with `x`/`y`, `text-color`, `hover-*` prefixes still work.
fn normalize_prop(key: &str) -> &str {
    match key {
        "x"                      => "left",
        "y"                      => "top",
        "x-offset"               => "offset-x",
        "y-offset"               => "offset-y",
        "text-color"             => "color",
        "hover-text-color"       => "color-hover",
        "hover-background-color" => "background-color-hover",
        other                    => other,
    }
}

/// Strip surrounding quotes / `url(...)` wrapper from a raw CSS value.
fn clean_value(s: &str) -> String {
    let s = s.trim();
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        return s[1..s.len()-1].to_string();
    }
    if let Some(inner) = s.strip_prefix("url(").and_then(|t| t.strip_suffix(')')) {
        return inner.trim().trim_matches(|c| c == '"' || c == '\'').to_string();
    }
    s.to_string()
}

/// Replace every `var(--name)` in `val` with the corresponding entry from `vars`.
/// Handles up to 8 levels of chaining (e.g. `--a: var(--b); --b: red`).
fn resolve_vars(val: &str, vars: &HashMap<String, String>) -> String {
    if !val.contains("var(") { return val.to_string(); }
    let mut result = val.to_string();
    for _ in 0..8 {
        if !result.contains("var(") { break; }
        let mut next = String::with_capacity(result.len());
        let mut rest = result.as_str();
        while let Some(start) = rest.find("var(--") {
            next.push_str(&rest[..start]);
            let after = start + 4; // skip "var("
            match rest[after..].find(')') {
                Some(end) => {
                    let name = &rest[after..after + end];
                    match vars.get(name) {
                        Some(v) => next.push_str(v),
                        None    => next.push_str(&rest[start..after + end + 1]),
                    }
                    rest = &rest[after + end + 1..];
                }
                None => { next.push_str(&rest[start..]); rest = ""; }
            }
        }
        next.push_str(rest);
        if next == result { break; }
        result = next;
    }
    result
}

/// HSL (all components 0..1) → (r, g, b) bytes.
fn hsl_to_rgb(h: f32, s: f32, l: f32) -> (u8, u8, u8) {
    fn hue(p: f32, q: f32, mut t: f32) -> f32 {
        if t < 0.0 { t += 1.0; } else if t > 1.0 { t -= 1.0; }
        if t < 1.0/6.0 { return p + (q-p)*6.0*t; }
        if t < 0.5     { return q; }
        if t < 2.0/3.0 { return p + (q-p)*(2.0/3.0-t)*6.0; }
        p
    }
    if s == 0.0 { let v = (l*255.0).round() as u8; return (v, v, v); }
    let q = if l < 0.5 { l*(1.0+s) } else { l+s-l*s };
    let p = 2.0*l - q;
    (
        (hue(p, q, h+1.0/3.0)*255.0).round() as u8,
        (hue(p, q, h        )*255.0).round() as u8,
        (hue(p, q, h-1.0/3.0)*255.0).round() as u8,
    )
}

/// CSS named colours (UI-relevant subset).
fn css_named_color(s: &str) -> Option<Rgba> {
    Some(match s {
        "black"                   => Rgba::BLACK,
        "white"                   => Rgba::WHITE,
        "transparent"             => Rgba::TRANSPARENT,
        "red"                     => Rgba::rgb(255,   0,   0),
        "green"                   => Rgba::rgb(  0, 128,   0),
        "lime"                    => Rgba::rgb(  0, 255,   0),
        "blue"                    => Rgba::rgb(  0,   0, 255),
        "yellow"                  => Rgba::rgb(255, 255,   0),
        "cyan"  | "aqua"          => Rgba::rgb(  0, 255, 255),
        "magenta" | "fuchsia"     => Rgba::rgb(255,   0, 255),
        "orange"                  => Rgba::rgb(255, 165,   0),
        "purple"                  => Rgba::rgb(128,   0, 128),
        "pink"                    => Rgba::rgb(255, 192, 203),
        "gray"  | "grey"          => Rgba::rgb(128, 128, 128),
        "darkgray"  | "darkgrey"  => Rgba::rgb(169, 169, 169),
        "lightgray" | "lightgrey" => Rgba::rgb(211, 211, 211),
        "silver"                  => Rgba::rgb(192, 192, 192),
        "navy"                    => Rgba::rgb(  0,   0, 128),
        "teal"                    => Rgba::rgb(  0, 128, 128),
        "maroon"                  => Rgba::rgb(128,   0,   0),
        "olive"                   => Rgba::rgb(128, 128,   0),
        _                         => return None,
    })
}

#[derive(Clone)]
pub struct Theme {
    styles: HashMap<String, HashMap<String, String>>,
}

impl Theme {
    pub fn load_or_create() -> Theme {
        match Self::try_load() {
            Ok(t)  => t,
            Err(e) => { eprintln!("Failed to load theme: {}", e); Self::parse_css(DEFAULT_THEME) }
        }
    }

    fn try_load() -> Result<Theme, Box<dyn Error>> {
        let path = crate::paths::place_config_file("tusk-launcher/theme.css")?;
        if !path.exists() {
            OpenOptions::new().write(true).create(true).open(&path)?.write_all(DEFAULT_THEME.as_bytes())?;
        }
        Ok(Self::parse_css(&read_to_string(&path)?))
    }

    fn parse_css(css: &str) -> Theme {
        let cleaned = strip_comments(css);

        // ── Pass 1: collect CSS custom properties (--name: value) ─────────────
        // Scoped globally; `:root {}` is the canonical location but any block works.
        let mut vars: HashMap<String, String> = HashMap::new();
        {
            let mut rest = cleaned.as_str();
            while let Some(open) = rest.find('{') {
                let inner = open + 1;
                match rest[inner..].find('}') {
                    None        => break,
                    Some(close) => {
                        for decl in rest[inner..inner+close].split(';') {
                            if let Some((k, v)) = decl.trim().split_once(':') {
                                let k = k.trim().to_lowercase();
                                if k.starts_with("--") { vars.insert(k, clean_value(v)); }
                            }
                        }
                        rest = &rest[inner + close + 1..];
                    }
                }
            }
        }

        // ── Pass 2: parse rule blocks into class-name → props map ─────────────
        let mut styles: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut rest = cleaned.as_str();
        while !rest.is_empty() {
            let Some(open) = rest.find('{') else { break };
            let selector = rest[..open].trim().to_lowercase();
            let inner = open + 1;
            let Some(close) = rest[inner..].find('}') else { break };
            let block = &rest[inner..inner + close];
            rest = &rest[inner + close + 1..];

            // Skip :root and @-rules (vars already handled above)
            if selector == ":root" || selector.starts_with('@') { continue; }

            // Strip leading '.' → ".app-button:hover" becomes "app-button:hover"
            let class = selector.trim_start_matches('.').trim().to_string();
            if class.is_empty() { continue; }

            let entry = styles.entry(class).or_default();
            for decl in block.split(';') {
                let decl = decl.trim();
                if decl.is_empty() { continue; }
                if let Some((k, v)) = decl.split_once(':') {
                    let k = k.trim().to_lowercase();
                    if k.is_empty() || k.starts_with("--") { continue; }
                    let v = resolve_vars(&clean_value(v), &vars);
                    entry.insert(normalize_prop(&k).to_string(), v);
                }
            }
        }

        Theme { styles }
    }

    pub fn get(&self, class: &str, prop: &str) -> Option<String> {
        self.styles.get(class)?.get(&prop.to_lowercase()).cloned()
    }

    pub fn parse_color(&self, s: &str) -> Option<Rgba> {
            let s = s.trim().to_lowercase();
        if s == "transparent" { return Some(Rgba::TRANSPARENT); }

        // rgb() / rgba()
        if s.starts_with("rgba(") || s.starts_with("rgb(") {
            let is_rgba = s.starts_with("rgba(");
            let inner   = s.strip_prefix(if is_rgba {"rgba("} else {"rgb("})?.strip_suffix(')')?;
            let p: Vec<&str> = inner.split(',').map(str::trim).collect();
            if p.len() < 3 { return None; }
            let r: u8  = p[0].parse().ok()?;
            let g: u8  = p[1].parse().ok()?;
            let b: u8  = p[2].parse().ok()?;
            let a: f32 = if is_rgba && p.len() == 4 { p[3].parse().ok()? } else { 1.0 };
            return Some(Rgba::new(r, g, b, (a*255.0) as u8));
        }

        // hsl() / hsla()
        if s.starts_with("hsla(") || s.starts_with("hsl(") {
            let is_hsla = s.starts_with("hsla(");
            let inner   = s.strip_prefix(if is_hsla {"hsla("} else {"hsl("})?.strip_suffix(')')?;
            let p: Vec<&str> = inner.split(',').map(str::trim).collect();
            if p.len() < 3 { return None; }
            let h = p[0].trim_end_matches("deg").parse::<f32>().ok()? / 360.0;
            let s = p[1].trim_end_matches('%').parse::<f32>().ok()? / 100.0;
            let l = p[2].trim_end_matches('%').parse::<f32>().ok()? / 100.0;
            let a: f32 = if is_hsla && p.len() == 4 { p[3].parse().ok()? } else { 1.0 };
            let (r, g, b) = hsl_to_rgb(h, s, l);
            return Some(Rgba::new(r, g, b, (a*255.0) as u8));
        }

        // #hex (3, 4, 6, 8 digit)
        if s.starts_with('#') {
            let h = s.trim_start_matches('#');
            return match h.len() {
                3 => Some(Rgba::rgb(
                    u8::from_str_radix(&h[0..1].repeat(2), 16).ok()?,
                    u8::from_str_radix(&h[1..2].repeat(2), 16).ok()?,
                    u8::from_str_radix(&h[2..3].repeat(2), 16).ok()?,
                )),
                4 => Some(Rgba::new(
                    u8::from_str_radix(&h[0..1].repeat(2), 16).ok()?,
                    u8::from_str_radix(&h[1..2].repeat(2), 16).ok()?,
                    u8::from_str_radix(&h[2..3].repeat(2), 16).ok()?,
                    u8::from_str_radix(&h[3..4].repeat(2), 16).ok()?,
                )),
                6 => Some(Rgba::rgb(
                    u8::from_str_radix(&h[0..2], 16).ok()?,
                    u8::from_str_radix(&h[2..4], 16).ok()?,
                    u8::from_str_radix(&h[4..6], 16).ok()?,
                )),
                8 => Some(Rgba::new(
                    u8::from_str_radix(&h[0..2], 16).ok()?,
                    u8::from_str_radix(&h[2..4], 16).ok()?,
                    u8::from_str_radix(&h[4..6], 16).ok()?,
                    u8::from_str_radix(&h[6..8], 16).ok()?,
                )),
                _ => None,
            };
        }

        css_named_color(&s)
    }

    pub fn get_px(&self, class: &str, prop: &str) -> Option<f32> {
        self.get(class, prop)?.trim_end_matches("px").parse().ok()
    }

    pub fn get_order(&self, sec: &str) -> i32 {
        self.get(sec, "order").and_then(|s| s.parse().ok()).unwrap_or(0)
    }

    pub fn get_position(&self, class: &str) -> Option<(f32, f32)> {
        // normalize_prop maps x→left and y→top at parse time.
        Some((self.get_px(class, "left")?, self.get_px(class, "top")?))
    }

    pub fn get_config(&self) -> Config {
        let mut config = Config::default();
        if let Some(props) = self.styles.get("config") {
            macro_rules! set {
                ($key:expr, $field:ident, $typ:ty) => {
                    if let Some(val) = props.get($key) {
                        if let Ok(parsed) = val.parse::<$typ>() { config.$field = parsed; }
                    }
                };
            }
            set!("enable-recent-apps",        enable_recent_apps,        bool);
            set!("max-search-results",         max_search_results,        usize);
            set!("enable-power-options",       enable_power_options,      bool);
            set!("show-time",                  show_time,                 bool);
            set!("enable-icons",               enable_icons,              bool);
            set!("show-settings-button",       show_settings_button,      bool);
            set!("enable-system-tray",         enable_system_tray,        bool);
            if let Some(val) = props.get("time-format") { config.time_format = val.clone(); }
            if let Some(val) = props.get("font")        { config.font = val.clone(); }
            if let Some(val) = props.get("time-order") {
                config.time_order = match val.as_str() {
                    "YmdHms" => TimeOrder::YmdHms,
                    "DmyHms" => TimeOrder::DmyHms,
                    _        => TimeOrder::MdyHms,
                };
            }
            for (key, field) in [
                ("power-commands",   &mut config.power_commands),
                ("restart-commands", &mut config.restart_commands),
                ("logout-commands",  &mut config.logout_commands),
            ] {
                if let Some(val) = props.get(key) {
                    *field = val.split(',').map(|s| s.trim().to_string()).collect();
                }
            }
        }
        config
    }

    pub fn get_text_color(&self, class: &str, hovered: bool) -> Option<Rgba> {
        if hovered {
            // :hover pseudo-class block first, then legacy color-hover suffix.
            self.get(&format!("{}:hover", class), "color")
                .or_else(|| self.get(class, "color-hover"))
                .or_else(|| self.get(class, "color"))
                .and_then(|s| self.parse_color(&s))
        } else {
            self.get(class, "color").and_then(|s| self.parse_color(&s))
        }
    }

    /// (background, hover background, corner radius in px) for a class.
    pub fn get_frame_props(&self, class: &str, default: Rgba) -> (Rgba, Option<Rgba>, f32) {
        let base  = self.get(class, "background-color")
                        .and_then(|s| self.parse_color(&s)).unwrap_or(default);
        // :hover pseudo-class block takes precedence over the legacy -hover suffix.
        let hover = self.get(&format!("{}:hover", class), "background-color")
                        .or_else(|| self.get(class, "background-color-hover"))
                        .and_then(|s| self.parse_color(&s));
        let round = self.get(class, "border-radius")
                        .and_then(|s| s.replace("px", "").trim().parse::<f32>().ok())
                        .unwrap_or(0.0);
        (base, hover, round)
    }
}

pub fn load_theme() -> Arc<Theme> { Arc::new(Theme::load_or_create()) }
