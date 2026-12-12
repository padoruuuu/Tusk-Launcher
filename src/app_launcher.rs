use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    sync::{Arc, LazyLock, Mutex},
    thread,
    time,
};

use serde::{Serialize, Deserialize};

// ============================================================================
// Public cache data structures (unchanged public API)
// ============================================================================

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct AppLaunchOptions {
    pub custom_command:    Option<String>,
    pub working_directory: Option<String>,
    pub environment_vars:  HashMap<String, String>,
}

impl std::fmt::Display for AppLaunchOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}|{}|{}",
            self.custom_command.as_deref().unwrap_or(""),
            self.working_directory.as_deref().unwrap_or(""),
            self.environment_vars.iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect::<Vec<_>>().join(",")
        )
    }
}

impl FromStr for AppLaunchOptions {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.splitn(3, '|').collect();
        if parts.len() != 3 { return Err("Invalid format".into()); }
        Ok(AppLaunchOptions {
            custom_command:    if parts[0].is_empty() { None } else { Some(parts[0].to_string()) },
            working_directory: if parts[1].is_empty() { None } else { Some(parts[1].to_string()) },
            environment_vars:  if parts[2].is_empty() {
                HashMap::new()
            } else {
                parts[2].split(',')
                    .filter_map(|e| e.split_once('='))
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            },
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct AppEntry {
    pub launch_options:   Option<AppLaunchOptions>,
    pub icon_path:        Option<String>,
    pub exec_command:     Option<String>,
    pub terminal_command: Option<String>,
    pub last_used:        Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct AppCache {
    pub apps: Vec<(String, AppEntry)>,
}

// ============================================================================
// Runtime app representation
//
// Replaces the bare (String, String, String) tuple with a struct that
// pre-computes the lowercase name, avoiding per-keystroke allocations in search.
// ============================================================================

struct App {
    name:       String,
    name_lower: String,   // computed once, used for every search
    exec:       String,
    icon:       String,
}

impl App {
    fn new(name: String, exec: String, icon: String) -> Self {
        let name_lower = name.to_lowercase();
        App { name, name_lower, exec, icon }
    }
}

const ICON_EXTS: &[&str] = &["png", "svg", "jpg", "jpeg", "ico"];

// ============================================================================
// Cache management
// ============================================================================

static CACHE_FILE: LazyLock<PathBuf> = LazyLock::new(|| {
    let path = crate::paths::config_home().join("tusk-launcher");
    fs::create_dir_all(&path).ok();
    path.join("app_cache.txt")
});

pub static APP_CACHE: LazyLock<Mutex<AppCache>> = LazyLock::new(|| {
    let cache = CACHE_FILE.exists()
        .then(|| fs::read_to_string(&*CACHE_FILE).ok())
        .flatten()
        .and_then(|s: String| deserialize_cache(&s).ok())
        .unwrap_or_default();
    Mutex::new(cache)
});

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n")
}

fn unescape(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut chars  = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('\\') => result.push('\\'),
                Some('t')  => result.push('\t'),
                Some('n')  => result.push('\n'),
                Some(other) => { result.push('\\'); result.push(other); }
                None       => result.push('\\'),
            }
        } else {
            result.push(c);
        }
    }
    result
}

fn serialize_cache(cache: &AppCache) -> String {
    let mut s = String::from("APP_CACHE_V4\n");
    for (app_name, entry) in &cache.apps {
        s.push_str(&format!("{}\t{}\t{}\t{}\t{}\t{}\n",
            escape(app_name),
            entry.launch_options.as_ref().map(|o| escape(&o.to_string())).unwrap_or_default(),
            entry.icon_path.as_ref().map(|s| escape(s)).unwrap_or_default(),
            entry.exec_command.as_ref().map(|s| escape(s)).unwrap_or_default(),
            entry.terminal_command.as_ref().map(|s| escape(s)).unwrap_or_default(),
            entry.last_used.map(|t| t.to_string()).unwrap_or_default(),
        ));
    }
    s
}

fn deserialize_cache(s: &str) -> Result<AppCache, Box<dyn std::error::Error>> {
    let mut lines   = s.lines();
    let version     = lines.next();
    let is_v4 = version == Some("APP_CACHE_V4");
    let is_v3 = version == Some("APP_CACHE_V3");
    let is_v2 = version == Some("APP_CACHE_V2");
    let is_v1 = version == Some("APP_CACHE_V1");

    if !is_v1 && !is_v2 && !is_v3 && !is_v4 {
        return Err("Unsupported cache version".into());
    }

    Ok(AppCache {
        apps: lines
            .filter(|l| !l.trim().is_empty())
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('\t').collect();
                if is_v4 && parts.len() == 6 {
                    Some((unescape(parts[0]), AppEntry {
                        launch_options:   (!parts[1].is_empty()).then(|| parts[1].parse().ok()).flatten(),
                        icon_path:        (!parts[2].is_empty()).then(|| unescape(parts[2])),
                        exec_command:     (!parts[3].is_empty()).then(|| unescape(parts[3])),
                        terminal_command: (!parts[4].is_empty()).then(|| unescape(parts[4])),
                        last_used:        (!parts[5].is_empty()).then(|| parts[5].parse().ok()).flatten(),
                    }))
                } else if is_v3 && parts.len() == 5 {
                    Some((unescape(parts[0]), AppEntry {
                        launch_options:   (!parts[1].is_empty()).then(|| parts[1].parse().ok()).flatten(),
                        icon_path:        (!parts[2].is_empty()).then(|| unescape(parts[2])),
                        exec_command:     (!parts[3].is_empty()).then(|| unescape(parts[3])),
                        terminal_command: (!parts[4].is_empty()).then(|| unescape(parts[4])),
                        last_used:        None,
                    }))
                } else if is_v2 && parts.len() == 4 {
                    Some((unescape(parts[0]), AppEntry {
                        launch_options:   (!parts[1].is_empty()).then(|| parts[1].parse().ok()).flatten(),
                        icon_path:        (!parts[2].is_empty()).then(|| unescape(parts[2])),
                        exec_command:     None,
                        terminal_command: (!parts[3].is_empty()).then(|| unescape(parts[3])),
                        last_used:        None,
                    }))
                } else if is_v1 && parts.len() == 3 {
                    Some((unescape(parts[0]), AppEntry {
                        launch_options:   (!parts[1].is_empty()).then(|| parts[1].parse().ok()).flatten(),
                        icon_path:        (!parts[2].is_empty()).then(|| unescape(parts[2])),
                        exec_command:     None,
                        terminal_command: None,
                        last_used:        None,
                    }))
                } else {
                    None
                }
            })
            .collect(),
    })
}

fn save_cache(cache: &AppCache) -> Result<(), Box<dyn std::error::Error>> {
    fs::write(&*CACHE_FILE, serialize_cache(cache))?;
    Ok(())
}

fn get_or_create_entry<'a>(cache: &'a mut AppCache, app_name: &str) -> &'a mut AppEntry {
    match cache.apps.iter().position(|(name, _)| name == app_name) {
        Some(idx) => &mut cache.apps[idx].1,
        None => {
            cache.apps.insert(0, (app_name.to_owned(), AppEntry::default()));
            &mut cache.apps[0].1
        }
    }
}

pub fn update_recent_apps(app_name: &str, enable_recent_apps: bool) -> Result<(), Box<dyn std::error::Error>> {
    if !enable_recent_apps { return Ok(()); }

    let mut cache    = APP_CACHE.lock().map_err(|e| format!("Lock error: {:?}", e))?;
    let timestamp    = time::SystemTime::now()
        .duration_since(time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs());

    if let Some(pos) = cache.apps.iter().position(|(name, _)| name == app_name) {
        let mut entry = cache.apps.remove(pos);
        entry.1.last_used = timestamp;
        cache.apps.insert(0, entry);
        save_cache(&cache)
    } else {
        Ok(())
    }
}

pub fn update_launch_options(app_name: &str, options: AppLaunchOptions) -> Result<(), Box<dyn std::error::Error>> {
    let mut cache = APP_CACHE.lock().map_err(|e| format!("Lock error: {:?}", e))?;
    get_or_create_entry(&mut cache, app_name).launch_options = Some(options);
    save_cache(&cache)
}

pub fn get_launch_options() -> HashMap<String, AppLaunchOptions> {
    APP_CACHE.lock()
        .ok()
        .map(|c| c.apps.iter()
            .filter_map(|(name, entry): &(String, AppEntry)| entry.launch_options.clone().map(|opts| (name.clone(), opts)))
            .collect()
        )
        .unwrap_or_default()
}

fn cache_app_metadata(app_name: &str, exec_cmd: &str, icon_path: &str) {
    if let Ok(mut cache) = APP_CACHE.lock() {
        let entry = get_or_create_entry(&mut cache, app_name);
        if entry.exec_command.is_none()                        { entry.exec_command     = Some(exec_cmd.to_string()); }
        if entry.icon_path.is_none() && !icon_path.is_empty() {
            // Canonicalize absolute paths so we never persist a symlink into the cache.
            // Symlinks appear with flatpak/snap icon exports, LibreOffice, and anything
            // installed outside /usr/share; storing the symlink rather than its real
            // target means a package update that moves the target silently breaks every
            // cached icon for that app. fs::canonicalize follows all symlinks and
            // resolves `..` segments; if it fails (path doesn't exist yet, or a
            // relative/bare name like "discord"), we fall back to the original string.
            let resolved = if icon_path.starts_with('/') {
                fs::canonicalize(icon_path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| icon_path.to_string())
            } else {
                icon_path.to_string()
            };
            entry.icon_path = Some(resolved);
        }
        if entry.terminal_command.is_none() {
            if let Some(term_cmd) = extract_terminal_command(exec_cmd) {
                entry.terminal_command = Some(term_cmd);
            }
        }
        let _ = save_cache(&cache);
    }
}

fn get_cached_data(app_name: &str) -> Option<(Option<String>, Option<String>, Option<String>)> {
    APP_CACHE.lock()
        .ok()
        .and_then(|cache| {
            cache.apps.iter()
                .find(|(name, _)| name == app_name)
                .map(|(_, entry)| (
                    entry.icon_path.clone(),
                    entry.exec_command.clone(),
                    entry.terminal_command.clone(),
                ))
        })
}

/// Drop cache entries for apps the filesystem scan no longer finds
/// (uninstalled programs), so they stop being listed or shown as recent.
fn prune_cache(installed: &HashSet<String>) {
    if let Ok(mut cache) = APP_CACHE.lock() {
        let before = cache.apps.len();
        cache.apps.retain(|(name, _)| installed.contains(name));
        if cache.apps.len() != before { let _ = save_cache(&cache); }
    }
}

/// Returns cached apps that have a known exec command. These are shown immediately
/// while the background filesystem scan is in progress.
fn get_all_cached_apps() -> Vec<App> {
    APP_CACHE.lock()
        .ok()
        .map(|cache| {
            cache.apps.iter()
                .filter_map(|(name, entry): &(String, AppEntry)| {
                    let exec = entry.exec_command.as_ref()?;
                    let icon = entry.icon_path.as_deref().unwrap_or("").to_string();
                    Some(App::new(name.clone(), exec.clone(), icon))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn resolve_icon_path(app_name: &str, icon_name: &str, config: &crate::theme::Config) -> Option<String> {
    if icon_name.is_empty() || !config.enable_icons { return None; }

    if let Some((cached_icon, _, _)) = get_cached_data(app_name) {
        if let Some(ref icon) = cached_icon {
            let p = Path::new(icon);
            if p.exists() {
                // Heal pre-existing symlink entries written before this fix:
                // resolve to the real path and re-save so the cache stays clean.
                if p.is_symlink() {
                    if let Ok(real) = fs::canonicalize(p) {
                        let real_str = real.to_string_lossy().into_owned();
                        if let Ok(mut cache) = APP_CACHE.lock() {
                            if let Some(entry) = cache.apps.iter_mut()
                                .find(|(n, _)| n == app_name).map(|(_, e)| e)
                            {
                                entry.icon_path = Some(real_str.clone());
                            }
                            let _ = save_cache(&cache);
                        }
                        return Some(real_str);
                    }
                    // Canonicalize failed — symlink is broken; fall through to fresh search.
                } else {
                    return Some(icon.clone());
                }
            }
            // Path doesn't exist (stale cache entry); fall through to fresh search.
        }
    }

    if Path::new(icon_name).exists() { return Some(icon_name.to_string()); }

    if let Some(appid) = icon_name.strip_prefix("steam_icon:") {
        return find_steam_icon(appid)
            .or_else(|| resolve_icon_path(app_name, appid, config));
    }

    if Path::new(icon_name).is_dir() {
        if let Some(icon_file) = find_icon_in_directory(icon_name) { return Some(icon_file); }
    }

    find_system_icon(icon_name)
}

fn find_steam_icon(appid: &str) -> Option<String> {
    let patterns = [
        format!("{}_header.jpg", appid),
        format!("{}_library_600x900.jpg", appid),
        format!("{}_library.png", appid),
        format!("{}_icon.png", appid),
        format!("{}.png", appid),
        format!("{}.jpg", appid),
        format!("{}.ico", appid),
    ];
    get_icon_search_paths().iter()
        .flat_map(|path| patterns.iter().map(move |pat| path.join(pat)))
        .find(|path| path.exists())
        .and_then(|path| path.to_str().map(String::from))
}

fn find_icon_in_directory(dir: &str) -> Option<String> {
    fs::read_dir(dir).ok()?
        .filter_map(Result::ok)
        .find(|entry| {
            entry.path().extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ICON_EXTS.contains(&ext.to_lowercase().as_str()))
                .unwrap_or(false)
        })
        .and_then(|entry| entry.path().to_str().map(String::from))
}

fn find_system_icon(icon_name: &str) -> Option<String> {
    const THEMES:     &[&str] = &["hicolor", "Adwaita", "gnome", "breeze", "oxygen"];
    const SIZES:      &[&str] = &["512x512", "256x256", "128x128", "64x64", "48x48", "32x32", "24x24", "16x16", "scalable"];
    const CATEGORIES: &[&str] = &["apps", "devices", "places", "mimetypes", "status", "actions"];

    let base_paths = get_icon_search_paths();

    // Pass 1: structured icon-theme layout  (base/theme/size/category/name.ext)
    let themed = base_paths.iter()
        .flat_map(|base| THEMES.iter().map(move |theme| base.join(theme)))
        .flat_map(|tp| SIZES.iter().map(move |sz| tp.join(sz)))
        .flat_map(|sp| CATEGORIES.iter().map(move |cat| sp.join(cat)))
        .flat_map(|cp| ICON_EXTS.iter().map(move |ext| cp.join(format!("{}.{}", icon_name, ext))))
        .find(|p| p.exists());

    if let Some(p) = themed { return p.to_str().map(String::from); }

    // Pass 2: flat directories — pixmaps layout is name.ext directly in the folder,
    // NOT theme/size/category/name.ext. Many distros ship icons here.
    let data_home = crate::paths::data_home();
    let flat_dirs: Vec<PathBuf> = [
        PathBuf::from("/usr/share/pixmaps"),
        PathBuf::from("/usr/local/share/pixmaps"),
    ].into_iter()
        .chain(crate::paths::data_dirs().into_iter().map(|d| d.join("pixmaps")))
        .chain(std::iter::once(data_home.join("icons")))
        .collect();

    flat_dirs.iter()
        .flat_map(|dir| ICON_EXTS.iter().map(move |ext| dir.join(format!("{}.{}", icon_name, ext))))
        .find(|p| p.exists())
        .and_then(|p| p.to_str().map(String::from))
}

fn get_icon_search_paths() -> Vec<PathBuf> {
    let data_home = crate::paths::data_home();
    let mut paths = vec![
        data_home.join("icons"),
        data_home.join("flatpak/exports/share/icons"),
    ];
    paths.extend(crate::paths::data_dirs().into_iter().flat_map(|dir| {
        [dir.join("icons"), dir.join("pixmaps")]
    }));
    paths.push(PathBuf::from("/usr/share/pixmaps"));
    paths.push(PathBuf::from("/var/lib/flatpak/exports/share/icons"));
    let hicolor = data_home.join("icons/hicolor");
    if hicolor.exists() { paths.push(hicolor); }
    paths
}

// ============================================================================
// Desktop entry parsing
// ============================================================================

/// A parsed `.desktop` file. `exec` is a ready-to-run shell command line.
#[derive(Clone)]
struct DesktopEntry {
    name:     String,
    exec:     String,
    icon:     String,
    /// `Path=` key: working directory the program must be started in.
    work_dir: Option<String>,
    /// The .desktop file this came from (used for `gio launch` fallback).
    source:   PathBuf,
}

fn log_launch(msg: &str) {
    use std::io::Write;
    let dir = crate::paths::cache_home_dir().join("tusk-launcher");
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join("launch.log")) {
        let _ = writeln!(f, "{}", msg);
    }
}

/// Working directories (`Path=`) of scanned entries, keyed by app name.
static WORK_DIRS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Undo the string-level escapes of the Desktop Entry spec (`\s \n \t \r \\`).
fn unescape_desktop_string(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c != '\\' { out.push(c); continue; }
        match it.next() {
            Some('s')  => out.push(' '),
            Some('n')  => out.push('\n'),
            Some('t')  => out.push('\t'),
            Some('r')  => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(o)    => { out.push('\\'); out.push(o); }
            None       => out.push('\\'),
        }
    }
    out
}

/// Split an `Exec=` value (already string-unescaped) into arguments using the
/// spec's quoting rules: double quotes group, and inside them `\"`, `` \` ``,
/// `\$` and `\\` are escapes.
fn split_exec_args(exec: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut in_q = false;
    let mut it = exec.chars().peekable();
    while let Some(c) = it.next() {
        if in_q {
            match c {
                '"'  => in_q = false,
                '\\' => match it.peek() {
                    Some('"') | Some('`') | Some('$') | Some('\\') => cur.push(it.next().unwrap()),
                    _ => cur.push('\\'),
                },
                _ => cur.push(c),
            }
        } else if c == '"' {
            in_q = true; have = true;
        } else if c.is_whitespace() {
            if have { args.push(std::mem::take(&mut cur)); have = false; }
        } else {
            cur.push(c); have = true;
        }
    }
    if have { args.push(cur); }
    args
}

fn shell_quote(a: &str) -> String {
    if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c)) {
        a.to_string()
    } else {
        format!("'{}'", a.replace('\'', "'\\''"))
    }
}

fn expand_tilde(p: &str) -> String {
    match (p.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(h)) => format!("{}/{}", h.trim_end_matches('/'), rest),
        _ => p.to_string(),
    }
}

fn find_in_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

/// Wrap `cmd` so it runs inside a terminal emulator (for `Terminal=true`).
fn wrap_in_terminal(cmd: &str) -> String {
    let q = shell_quote(cmd);
    if let Ok(t) = std::env::var("TERMINAL") {
        if !t.trim().is_empty() { return format!("{} -e sh -c {}", t.trim(), q); }
    }
    for (bin, flag) in [("x-terminal-emulator", "-e"), ("kitty", ""), ("alacritty", "-e"),
                        ("foot", ""), ("wezterm", "start --"), ("konsole", "-e"),
                        ("gnome-terminal", "--"), ("xfce4-terminal", "-x"),
                        ("kgx", "--"), ("xterm", "-e")] {
        if find_in_path(bin) {
            return format!("{} {} sh -c {}", bin, flag, q).replace("  ", " ");
        }
    }
    cmd.to_string()
}

fn parse_desktop_entry(path: &Path) -> Option<DesktopEntry> {
    let content = fs::read_to_string(path).ok()?;
    let mut in_main  = false;
    let (mut name, mut exec, mut icon, mut work_dir, mut url) = (None, None, None, None, None);
    let mut terminal = false;
    let mut hidden   = false;
    let mut try_exec: Option<String> = None;
    let mut kind     = String::new();

    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main || line.starts_with('#') { continue; }
        if let Some((key, value)) = line.split_once('=') {
            let value = value.trim().to_string();
            match key.trim() {
                "Type"     => kind     = value,
                "Name"     if name.is_none()     => name     = Some(unescape_desktop_string(&value)),
                "Exec"     if exec.is_none()     => exec     = Some(value),
                "Icon"     if icon.is_none()     => icon     = Some(value),
                "Path"     if work_dir.is_none() => work_dir = Some(expand_tilde(&unescape_desktop_string(&value))),
                "URL"      if url.is_none()      => url      = Some(value),
                "Terminal" => terminal = value.eq_ignore_ascii_case("true"),
                "Hidden"   => hidden   = value.eq_ignore_ascii_case("true"),
                "TryExec"  if try_exec.is_none() => try_exec = Some(expand_tilde(&unescape_desktop_string(&value))),
                _ => {}
            }
        }
    }
    if hidden { return None; }
    // Per spec, a TryExec binary that no longer exists means "not installed".
    if let Some(t) = &try_exec {
        let present = if t.starts_with('/') { Path::new(t).exists() } else { find_in_path(t) };
        if !present { return None; }
    }

    let name = name.unwrap_or_else(|| {
        path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    });
    if name.is_empty() { return None; }

    // "Link" style desktop files (KDE/GNOME "create link") have no Exec, only URL=.
    let command = if let (Some(u), true) = (&url, exec.is_none() || kind == "Link") {
        format!("xdg-open {}", shell_quote(u))
    } else {
        let raw  = unescape_desktop_string(&exec?);
        let icon_v = icon.clone().unwrap_or_default();
        let mut argv: Vec<String> = Vec::new();
        for arg in split_exec_args(&raw) {
            if arg == "%i" {
                if !icon_v.is_empty() { argv.push("--icon".into()); argv.push(icon_v.clone()); }
                continue;
            }
            // Expand/strip field codes inside this argument.
            let mut out = String::new();
            let mut it = arg.chars();
            while let Some(c) = it.next() {
                if c != '%' { out.push(c); continue; }
                match it.next() {
                    Some('%') => out.push('%'),
                    Some('c') => out.push_str(&name),
                    Some('k') => out.push_str(&path.to_string_lossy()),
                    Some(_)   => {}            // %f %F %u %U %d %D %n %N %v %m %i: dropped
                    None      => {}
                }
            }
            if !out.is_empty() || !arg.contains('%') { argv.push(out); }
        }
        if argv.is_empty() { return None; }
        argv[0] = expand_tilde(&argv[0]);
        argv.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" ")
    };

    let command = if terminal { wrap_in_terminal(&command) } else { command };
    Some(DesktopEntry { name, exec: command, icon: icon.unwrap_or_default(), work_dir, source: path.to_path_buf() })
}

/// Collect `.desktop` files from `dir`, descending up to `depth` sub-folders
/// (Wine and some menus keep entries in nested folders).
fn collect_desktop_files(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.filter_map(Result::ok) {
        let p = entry.path();
        if p.is_dir() {
            if depth > 0 { collect_desktop_files(&p, depth - 1, out); }
        } else if p.extension().map_or(false, |e| e == "desktop") {
            out.push(p);
        }
    }
}

/// The user's Desktop folder (`XDG_DESKTOP_DIR`, defaulting to `~/Desktop`).
fn desktop_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    let cfg  = crate::paths::config_home().join("user-dirs.dirs");
    if let Ok(c) = fs::read_to_string(cfg) {
        for l in c.lines() {
            if let Some(v) = l.trim().strip_prefix("XDG_DESKTOP_DIR=") {
                let v = v.trim().trim_matches('"').replace("$HOME", &home);
                if v.starts_with('/') { return Some(PathBuf::from(v)); }
            }
        }
    }
    Some(PathBuf::from(home).join("Desktop"))
}

fn get_desktop_entries() -> Vec<DesktopEntry> {
    let data_home = crate::paths::data_home();
    let mut app_dirs: Vec<PathBuf> = crate::paths::data_dirs().into_iter()
        .map(|d| d.join("applications"))
        .collect();
    app_dirs.push(data_home.join("applications"));
    app_dirs.push(data_home.join("flatpak/exports/share/applications"));

    let mut files = Vec::new();
    for d in &app_dirs { collect_desktop_files(d, 3, &mut files); }
    // Links the user created on the desktop.
    if let Some(d) = desktop_dir() { collect_desktop_files(&d, 0, &mut files); }

    let entries: Vec<DesktopEntry> = files.iter().filter_map(|f| parse_desktop_entry(f)).collect();
    if let Ok(mut wd) = WORK_DIRS.lock() {
        for e in &entries {
            if let Some(w) = &e.work_dir { wd.insert(e.name.clone(), w.clone()); }
        }
    }
    entries
}

// ============================================================================
// Steam integration
// ============================================================================

fn get_steam_entries() -> Vec<(String, String, String)> {
    let home = match std::env::var("HOME") {
        Ok(home) => home,
        Err(_)   => return Vec::new(),
    };
    let steam_path = PathBuf::from(&home).join(".local/share/Steam");
    if !steam_path.exists() { return Vec::new(); }

    let library_paths = get_steam_library_paths(&steam_path);
    let mut seen_appids = HashSet::new();

    library_paths.into_iter()
        .map(|lib| lib.join("steamapps"))
        .filter(|path| path.exists())
        .filter_map(|steamapps| fs::read_dir(steamapps).ok())
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("appmanifest_"))
        .filter_map(|entry| parse_steam_manifest(&entry.path(), &mut seen_appids))
        .collect()
}

fn get_steam_library_paths(steam_path: &PathBuf) -> Vec<PathBuf> {
    let mut paths = vec![steam_path.clone()];
    if let Ok(content) = fs::read_to_string(steam_path.join("steamapps/libraryfolders.vdf")) {
        for line in content.lines() {
            if line.contains("\"path\"") {
                if let Some(path_str) = line.split('"').nth(3) {
                    let lib_path = PathBuf::from(path_str);
                    if lib_path.exists() && !paths.contains(&lib_path) {
                        paths.push(lib_path);
                    }
                }
            }
        }
    }
    paths
}

fn parse_steam_manifest(path: &PathBuf, seen_appids: &mut HashSet<String>) -> Option<(String, String, String)> {
    let content    = fs::read_to_string(path).ok()?;
    let mut appid  = None;
    let mut name   = None;
    let mut installdir = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if appid.is_none()      { appid      = extract_quoted_value(trimmed, "appid"); }
        if name.is_none()       { name       = extract_quoted_value(trimmed, "name"); }
        if installdir.is_none() { installdir = extract_quoted_value(trimmed, "installdir"); }
    }

    let appid      = appid?;
    let name       = name?;
    let installdir = installdir?;

    if !seen_appids.insert(appid.clone()) { return None; }

    let icon_path = determine_steam_icon_path(path, &appid, &installdir);
    Some((name, format!("steam steam://rungameid/{}", appid), icon_path))
}

fn extract_quoted_value(line: &str, key: &str) -> Option<String> {
    line.starts_with(&format!("\"{}\"", key))
        .then(|| line.split('"').nth(3).map(String::from))
        .flatten()
}

fn determine_steam_icon_path(manifest_path: &PathBuf, appid: &str, installdir: &str) -> String {
    let icon_dir = manifest_path.parent().unwrap().join("common").join(installdir);
    if icon_dir.exists() && has_icon_files(&icon_dir) {
        icon_dir.to_string_lossy().to_string()
    } else {
        format!("steam_icon:{}", appid)
    }
}

fn has_icon_files(dir: &PathBuf) -> bool {
    fs::read_dir(dir)
        .ok()
        .map(|entries| entries.filter_map(Result::ok).any(|entry| {
            entry.path().extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ICON_EXTS.contains(&ext.to_lowercase().as_str()))
                .unwrap_or(false)
        }))
        .unwrap_or(false)
}

// ============================================================================
// Search helpers
// ============================================================================

/// Filter `apps` by `query_lower` (already lowercased by the caller) and
/// return up to `max` indices. Storing indices avoids cloning strings on
/// every keystroke.
fn search_apps(query_lower: &str, apps: &[App], max: usize) -> Vec<usize> {
    apps.iter()
        .enumerate()
        .filter(|(_, app)| app.name_lower.contains(query_lower))
        .take(max)
        .map(|(i, _)| i)
        .collect()
}

/// Return indices of the most-recently-used apps.
///
/// Old implementation was O(n × m): for each entry in APP_CACHE it did a
/// linear scan of `apps`. The new version builds a name→index HashMap first
/// for O(1) lookups, making the whole thing O(n + m).
fn get_recent_indices(apps: &[App], config: &crate::theme::Config) -> Vec<usize> {
    let name_to_idx: HashMap<&str, usize> = apps.iter()
        .enumerate()
        .map(|(i, app)| (app.name.as_str(), i))
        .collect();

    APP_CACHE.lock()
        .ok()
        .map(|cache| {
            cache.apps.iter()
                .filter_map(|(name, _): &(String, AppEntry)| name_to_idx.get(name.as_str()).copied())
                .take(config.max_search_results)
                .collect()
        })
        .unwrap_or_default()
}

// ============================================================================
// App launch
// ============================================================================

fn extract_terminal_command(exec_cmd: &str) -> Option<String> {
    let cleaned = exec_cmd.split_whitespace().next()?.trim_start_matches("env ");
    cleaned.split('/').last()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
        .map(String::from)
}

/// If the command's program is a relative path (e.g. `./bbhost`, as written by
/// "create launcher" dialogs that don't record a working folder) and it doesn't
/// exist under `dir`, look for it in a few likely folders, then do a small
/// bounded search under $HOME. Returns the folder to run the command from.
fn resolve_relative_program(exec: &str, dir: &Path, extra: &[PathBuf]) -> Option<PathBuf> {
    let prog = exec.split_whitespace()
        .find(|t| *t != "env" && !(t.contains('=') && !t.contains('/') && !t.starts_with('\'')))?
        .trim_matches('\'');
    if prog.starts_with('/') { return None; }
    if !prog.contains('/') && find_in_path(prog) { return None; }
    let rel = Path::new(prog.strip_prefix("./").unwrap_or(prog));
    if dir.join(rel).exists() { return None; }

    let home = PathBuf::from(std::env::var("HOME").ok()?);
    let mut cands: Vec<PathBuf> = extra.to_vec();
    cands.extend(desktop_dir());
    cands.push(home.clone());
    for c in &cands {
        if c.join(rel).is_file() { return Some(c.clone()); }
    }
    // Breadth-first, visible folders only, depth <= 4, capped.
    let mut level = vec![home];
    let mut seen = 0usize;
    for _ in 0..4 {
        let mut next = Vec::new();
        for d in &level {
            let Ok(rd) = fs::read_dir(d) else { continue };
            for e in rd.filter_map(Result::ok) {
                seen += 1;
                if seen > 30_000 { return None; }
                let p = e.path();
                if e.file_name().to_string_lossy().starts_with('.') || !p.is_dir() { continue; }
                if p.join(rel).is_file() { return Some(p); }
                next.push(p);
            }
        }
        level = next;
    }
    None
}

fn launch_app(
    app_name: &str,
    exec_cmd: &str,
    icon_path: &str,
    options: &Option<AppLaunchOptions>,
    enable_recent_apps: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    // Re-read the .desktop file now so a stale cached command never wins.
    let fresh = get_desktop_entries().into_iter().find(|e| e.name == app_name);
    let source_dir = fresh.as_ref().and_then(|e| e.source.parent().map(Path::to_path_buf));
    let exec_owned = fresh.as_ref().map(|e| e.exec.clone()).unwrap_or_else(|| exec_cmd.to_string());
    let exec_cmd: &str = &exec_owned;
    let desktop_dir = fresh.and_then(|e| e.work_dir)
        .or_else(|| WORK_DIRS.lock().ok().and_then(|m| m.get(app_name).cloned()))
        .filter(|d| Path::new(d).is_dir());

    if let Ok(mut cache) = APP_CACHE.lock() {
        // Overwrite stale cached command (cache_app_metadata only fills blanks).
        get_or_create_entry(&mut cache, app_name).exec_command = Some(exec_cmd.to_string());
    }
    cache_app_metadata(app_name, exec_cmd, icon_path);
    if enable_recent_apps { update_recent_apps(app_name, true)?; }

    let home_dir = std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| "No home directory")?;

    let (cmd, dir_ref) = match options {
        Some(opts) => {
            let command = compose_command(opts.custom_command.as_deref(), exec_cmd);
            let dir = opts.working_directory.as_deref()
                .or(desktop_dir.as_deref())
                .unwrap_or_else(|| home_dir.to_str().unwrap_or(""));
            (command, dir)
        }
        None => (exec_cmd.to_string(), desktop_dir.as_deref().unwrap_or_else(|| home_dir.to_str().unwrap_or(""))),
    };

    let mut dir: String = dir_ref.to_string();
    if let Some(found) = resolve_relative_program(exec_cmd, Path::new(&dir), &source_dir.into_iter().collect::<Vec<_>>()) {
        dir = found.to_string_lossy().into_owned();
        // Remember it so later launches skip the search (shows up as -w <dir>).
        let mut o = options.clone().unwrap_or_default();
        o.working_directory = Some(dir.clone());
        let _ = update_launch_options(app_name, o);
    }
    let dir: &str = &dir;

    let try_launch = |command_str: &str| -> Result<(), std::io::Error> {
        let mut command = Command::new("sh");
        command.arg("-c").arg(command_str).current_dir(dir);
        if let Some(opts) = options {
            for (key, value) in &opts.environment_vars { command.env(key, value); }
        }
        // Own process group so the app survives the launcher closing.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let errlog = crate::paths::cache_home_dir().join("tusk-launcher/launch-stderr.log");
        let _ = fs::create_dir_all(errlog.parent().unwrap());
        let err_stdio = fs::OpenOptions::new().create(true).append(true).open(&errlog)
            .map(Stdio::from).unwrap_or_else(|_| Stdio::null());
        log_launch(&format!("[{}] launching: {} (dir: {})", app_name, command_str, dir));
        let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(err_stdio).spawn()?;
        std::thread::sleep(std::time::Duration::from_millis(300));
        match child.try_wait() {
            Ok(Some(status)) if !status.success() => {
                log_launch(&format!("[{}] exited early with {}", app_name, status));
                Err(std::io::Error::new(std::io::ErrorKind::Other, "Process exited with error"))
            }
            Ok(Some(_)) | Ok(None) => Ok(()),
            Err(e) => Err(e),
        }
    };

    try_launch(&cmd)
        .or_else(|_| {
            if let Some(opts) = options {
                if let Some(custom_cmd) = &opts.custom_command { return try_launch(custom_cmd); }
            }
            Err(std::io::Error::new(std::io::ErrorKind::Other, "Custom command fallback not available"))
        })
        .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)
}

/// Combine the user's launch options with the app's own command.
/// `%command%` is substituted; a leading `-flag` is appended to the app's
/// arguments; other text is a wrapper placed before it (a lone word replaces it).
fn compose_command(custom: Option<&str>, exec_cmd: &str) -> String {
    match custom {
        None => exec_cmd.to_string(),
        Some(c) if c.trim() == "%command%" => exec_cmd.to_string(),
        Some(c) if c.contains("%command%") => c.replace("%command%", exec_cmd),
        Some(c) if c.trim_start().starts_with('-') => format!("{} {}", exec_cmd, c.trim()),
        Some(c) if !c.trim().contains(' ') => c.to_string(),
        Some(c) => format!("{} {}", c, exec_cmd),
    }
}

fn parse_launch_options_input(input: &str, _original_command: Option<String>) -> AppLaunchOptions {
    let mut parts         = input.split_whitespace().peekable();
    let mut options       = AppLaunchOptions::default();
    let mut command_parts = Vec::new();

    while let Some(part) = parts.next() {
        match part {
            "-e" => {
                if let Some(env_var) = parts.next() {
                    if let Some((key, value)) = env_var.split_once('=') {
                        options.environment_vars.insert(key.to_string(), value.to_string());
                    }
                }
            }
            "-w" => {
                if let Some(dir) = parts.next() { options.working_directory = Some(dir.to_string()); }
            }
            _ => {
                command_parts.push(part.to_string());
                command_parts.extend(parts.map(|s| s.to_string()));
                break;
            }
        }
    }

    if !command_parts.is_empty() { options.custom_command = Some(command_parts.join(" ")); }
    options
}

// ============================================================================
// AppLauncher
// ============================================================================

pub struct AppLauncher {
    query:          String,
    /// All known apps. Starts with cache contents; background scan appends new ones.
    apps:           Vec<App>,
    /// Indices into `apps` – avoids cloning strings on every query change.
    results:        Vec<usize>,
    quit:           bool,
    config:         crate::theme::Config,
    launch_options: HashMap<String, AppLaunchOptions>,
    /// Receives fresh apps from the background filesystem scan.
    pending_scan:   Arc<Mutex<Option<Vec<App>>>>,
}

impl Default for AppLauncher {
    fn default() -> Self {
        let config = crate::theme::Config::default();

        // Show cached apps immediately so the launcher is usable at once.
        let apps = get_all_cached_apps();
        let launch_options = get_launch_options();

        let results = if config.enable_recent_apps {
            get_recent_indices(&apps, &config)
        } else {
            Vec::new()
        };

        // Scan the filesystem for fresh entries on a background thread.
        // The main thread never blocks waiting for this.
        let pending_scan: Arc<Mutex<Option<Vec<App>>>> = Arc::new(Mutex::new(None));
        {
            let pending_clone = Arc::clone(&pending_scan);
            thread::spawn(move || {
                let mut fresh: Vec<App> = get_desktop_entries()
                    .into_iter()
                    .map(|e| (e.name, e.exec, e.icon))
                    .chain(get_steam_entries())
                    .map(|(name, exec, icon)| App::new(name, exec, icon))
                    .collect();

                // Deduplicate by name while preserving discovery order.
                let mut seen = HashSet::new();
                fresh.retain(|app| seen.insert(app.name.clone()));

                if let Ok(mut guard) = pending_clone.lock() {
                    *guard = Some(fresh);
                }
            });
        }

        AppLauncher { query: String::new(), apps, results, quit: false, config, launch_options, pending_scan }
    }
}

impl AppLauncher {
    /// Called each frame. Merges any freshly scanned apps into `self.apps`
    /// without blocking (uses `try_lock` so it never stalls the UI).
    fn poll_pending_scan(&mut self) {
        // try_lock: never stall the render thread waiting for the scan thread.
        let fresh = match self.pending_scan.try_lock() {
            Ok(mut guard) => guard.take(),
            Err(_)        => return,
        };

        let Some(fresh) = fresh else { return };

        // Anything cached but not found by the scan has been uninstalled.
        // (An empty scan is treated as a failed scan, never as "nothing installed".)
        if !fresh.is_empty() {
            let installed: HashSet<String> = fresh.iter().map(|a| a.name.clone()).collect();
            self.apps.retain(|a| installed.contains(&a.name));
            prune_cache(&installed);
        }

        // Merge: append new entries; refresh the command of known ones, since
        // a cached command can be stale and the .desktop file is authoritative.
        let existing: HashSet<String> = self.apps.iter().map(|a| a.name.clone()).collect();
        for app in fresh {
            if !existing.contains(&app.name) {
                self.apps.push(app);
            } else if let Some(old) = self.apps.iter_mut().find(|a| a.name == app.name) {
                old.exec = app.exec;
                if !app.icon.is_empty() { old.icon = app.icon; }
            }
        }

        // Indices into `apps` may have shifted: always rebuild the result list.
        let q = self.query.to_lowercase();
        self.results = if q.is_empty() && self.config.enable_recent_apps {
            get_recent_indices(&self.apps, &self.config)
        } else if !q.is_empty() {
            search_apps(&q, &self.apps, self.config.max_search_results)
        } else {
            Vec::new()
        };
    }

    fn launch_first_result(&mut self) {
        if let Some(&idx) = self.results.first() {
            let app     = &self.apps[idx];
            let options = self.launch_options.get(&app.name).cloned();
            if launch_app(&app.name, &app.exec, &app.icon, &options, self.config.enable_recent_apps).is_ok() {
                self.quit = true;
            }
        }
    }

    fn get_app_command(&self, app_name: &str) -> Option<String> {
        self.apps.iter().find(|a| a.name == app_name).map(|a| a.exec.clone())
    }
}

impl crate::gui::AppInterface for AppLauncher {
    fn update(&mut self) {
        // Integrate any background-scanned apps without blocking.
        self.poll_pending_scan();

        if self.quit { std::process::exit(0); }
    }

    fn handle_input(&mut self, input: &str) {
        match input {
            s if s.starts_with("LAUNCH_OPTIONS:") => {
                let parts: Vec<&str> = s.splitn(3, ':').collect();
                if parts.len() >= 3 {
                    let (app_name, opts_str) = (parts[1], parts[2]);
                    let orig_cmd = self.get_app_command(app_name);
                    let opts     = parse_launch_options_input(opts_str, orig_cmd);
                    self.launch_options.insert(app_name.to_string(), opts.clone());
                    let _ = update_launch_options(app_name, opts);
                    self.query.clear();
                }
            }
            "ESC"   => self.quit = true,
            "ENTER" => self.launch_first_result(),
            "P" if self.config.enable_power_options => crate::system::power_off(&self.config),
            "R" if self.config.enable_power_options => crate::system::restart(&self.config),
            "L" if self.config.enable_power_options => crate::system::logout(&self.config),
            _ => {
                self.query   = input.to_string();
                // Pre-lowercase once per query change, not once per app per query change.
                let q_lower  = self.query.to_lowercase();
                self.results = if self.config.enable_recent_apps && q_lower.trim().is_empty() {
                    get_recent_indices(&self.apps, &self.config)
                } else {
                    search_apps(&q_lower, &self.apps, self.config.max_search_results)
                };
            }
        }
    }

    fn should_quit(&self) -> bool { self.quit }

    fn get_query(&self) -> String { self.query.clone() }

    fn get_search_results(&self) -> Vec<String> {
        self.results.iter()
            .filter_map(|&i| self.apps.get(i))
            .map(|a| a.name.clone())
            .collect()
    }

    fn get_time(&self) -> String {
        crate::system::get_current_time(&self.config)
    }

    fn launch_app(&mut self, app_name: &str) {
        // Find by name in the result set (small, typically ≤5 items).
        if let Some(&idx) = self.results.iter().find(|&&i| self.apps[i].name == app_name) {
            let app     = &self.apps[idx];
            let options = self.launch_options.get(&app.name).cloned();
            if launch_app(&app.name, &app.exec, &app.icon, &options, self.config.enable_recent_apps).is_ok() {
                self.quit = true;
            }
        }
    }

    fn get_icon_path(&self, app_name: &str) -> Option<String> {
        self.results.iter()
            .find(|&&i| self.apps[i].name == app_name)
            .and_then(|&i| resolve_icon_path(&self.apps[i].name, &self.apps[i].icon, &self.config))
    }

    fn get_formatted_launch_options(&self, app_name: &str) -> String {
        self.launch_options.get(app_name).map(|opts| {
            let mut result = String::new();
            for (key, value) in &opts.environment_vars {
                result.push_str(&format!("-e {}={} ", key, value));
            }
            if let Some(dir) = &opts.working_directory {
                result.push_str(&format!("-w {} ", dir));
            }
            if let Some(cmd) = &opts.custom_command {
                result.push_str(cmd);
            }
            result.trim().to_string()
        }).unwrap_or_default()
    }
}

#[cfg(test)]
mod desktop_entry_tests {
    use super::*;

    fn parse(body: &str) -> Option<DesktopEntry> {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("tusk_test_{}_{}.desktop", std::process::id(), n));
        fs::write(&p, body).unwrap();
        let r = parse_desktop_entry(&p);
        let _ = fs::remove_file(&p);
        r
    }

    #[test]
    fn quoted_exec_and_path() {
        let e = parse("[Desktop Entry]\nType=Application\nName=My App\nPath=/tmp\nExec=\"/opt/My App/run.sh\" --flag %U\n[Desktop Action x]\nExec=other\n").unwrap();
        assert_eq!(e.exec, "'/opt/My App/run.sh' --flag");
        assert_eq!(e.work_dir.as_deref(), Some("/tmp"));
    }

    #[test]
    fn launch_option_composition() {
        use super::compose_command as c;
        assert_eq!(c(Some("--ozone-platform=wayland"), "/usr/bin/discord"), "/usr/bin/discord --ozone-platform=wayland");
        assert_eq!(c(Some("--a --b"), "app"), "app --a --b");
        assert_eq!(c(Some("gamemoderun %command% -x"), "app"), "gamemoderun app -x");
        assert_eq!(c(Some("mangohud ./run"), "app"), "mangohud ./run app");
        assert_eq!(c(None, "app"), "app");
    }

    #[test]
    fn env_prefix_and_quoted_args() {
        let e = parse("[Desktop Entry]\nName=W\nExec=env WINEPREFIX=\"/home/u/my prefix\" wine \"C:/a b.lnk\"\n").unwrap();
        assert_eq!(e.exec, "env 'WINEPREFIX=/home/u/my prefix' wine 'C:/a b.lnk'");
    }

    #[test]
    fn link_type() {
        let e = parse("[Desktop Entry]\nType=Link\nName=L\nURL=file:///tmp/x\n").unwrap();
        assert_eq!(e.exec, "xdg-open file:///tmp/x");
    }

    #[test]
    fn finds_relative_program_dir() {
        let home = std::env::temp_dir().join(format!("tusk_home_{}", std::process::id()));
        let game = home.join("Games/bb");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("bbhost"), "#!/bin/sh\n").unwrap();
        unsafe { std::env::set_var("HOME", &home); }
        let found = resolve_relative_program(
            "SDL_VIDEODRIVER=wayland SDL_VIDEO_DRIVER=wayland ./bbhost", &home, &[]);
        assert_eq!(found, Some(game));
        assert_eq!(resolve_relative_program("/bin/sh", &home, &[]), None);
        assert_eq!(resolve_relative_program("sh -c x", &home, &[]), None);
        let _ = fs::remove_dir_all(&home);
    }
}
