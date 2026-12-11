//! SNI (StatusNotifierItem) host + watcher + DBusMenu implementation.
//!
//! Design:
//! - Claims `org.kde.StatusNotifierWatcher` so new apps register directly.
//! - Queries existing watchers for already-registered items on startup.
//! - Subscribes to `StatusNotifierItemRegistered` signals from all watchers.
//! - Per-item signal tasks refresh icons on `NewIcon` / `NewStatus` / etc.
//! - Items removed when their bus name vanishes.
//!
//! ## Synchronous by design — no tokio
//!
//! This module talks to D-Bus (the tray protocol is D-Bus-specified; there's
//! no way around that — see the discussion that led here) but does it
//! without pulling in a full async runtime. `zbus`'s *default* backend
//! (`async-io`, not `tokio`) already spawns its own small self-driving
//! background thread the moment you build a connection — confirmed straight
//! from zbus's source (`connection/builder.rs::start_internal_executor`):
//! zbus runs its own executor loop on a dedicated OS thread whenever it
//! isn't handed a `tokio` runtime. Combined with the `blocking-api` feature
//! (`zbus::blocking::Connection`, `zbus::blocking::MessageIterator`,
//! `zbus::blocking::fdo::DBusProxy`), that means every piece of *our* code
//! that used to be `async fn ... .await` can just be a plain blocking
//! function on its own `std::thread` — zbus drives the actual wire protocol
//! itself, in the background, regardless. Net effect: `tokio` + `mio` +
//! `socket2` drop out of the dependency graph entirely, replaced by
//! zbus's already-tiny `async-io` backend (whose one non-trivial
//! dependency, `polling`, was already forced into the build anyway by
//! `calloop`, which `winit`'s Wayland backend requires).
//!
//! Two concurrency patterns replace what tokio used to do:
//! - **Every previously-`tokio::spawn`ed task is now `std::thread::spawn`.**
//!   Probing dozens of bus names concurrently, watching several signal
//!   types per tray item, retry-backoff loops — all just OS threads now.
//!   Fine at this scale (a handful to a few dozen tray items).
//! - **Per-call timeouts are now per-connection.** `tokio::time::timeout`
//!   wrapped individual awaits; `zbus::blocking::connection::Builder::method_timeout`
//!   applies one timeout to every call made on a connection instead. Two
//!   dedicated connections (`Conns::probe`, 2s — speculative introspection
//!   of maybe-nonexistent objects; `Conns::fetch`, 5s — confirmed property
//!   /pixmap/menu fetches) reproduce the original's two timeout tiers. The
//!   one real behavior difference: the original also capped a couple of
//!   *whole sequences* of calls (e.g. "give up on this bus name after 5s
//!   total, how ever many calls that takes") — per-connection timeouts
//!   only cap each individual call. [`with_deadline`] restores that
//!   aggregate cap at the two spots that had it, via a watchdog thread +
//!   `mpsc::Receiver::recv_timeout` instead of `tokio::time::timeout`: the
//!   work still runs to completion on its own thread even if the deadline
//!   is missed, but the caller stops waiting and moves on.
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use zbus::blocking::connection::Builder as ConnectionBuilder;
use zbus::blocking::Connection;
use zbus::interface;
use crate::theme::Config;

// ============================================================================
// Constants
// ============================================================================

const T_PROBE: Duration = Duration::from_secs(2);
const T_FETCH: Duration = Duration::from_secs(5);

const SNI_INTERFACES: &[&str] = &[
    "org.kde.StatusNotifierItem",
    "org.ayatana.AppIndicator",
    "org.freedesktop.StatusNotifierItem",
    "org.ayatana.NotificationItem",
];

const SNI_PATHS: &[&str] = &[
    "/StatusNotifierItem",
    "/org/kde/StatusNotifierItem",
];

const WATCHER_NAMES: &[&str] = &[
    "org.kde.StatusNotifierWatcher",
    "org.freedesktop.StatusNotifierWatcher",
];

// ============================================================================
// Public types
// ============================================================================

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrayStatus { #[default] Active, Passive, NeedsAttention }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ToggleType { #[default] None, Checkmark, Radio }

#[derive(Clone, Debug, Default)]
pub struct MenuItem {
    pub id:           i32,
    pub label:        String,
    pub enabled:      bool,
    pub is_separator: bool,
    pub toggle_type:  ToggleType,
    pub toggle_state: i32,
    pub children:     Vec<MenuItem>,
}

#[derive(Clone, Debug, Default)]
pub struct TrayIcon {
    pub id:              String,
    pub bus_name:        String,
    pub obj_path:        String,
    /// Well-known name the item registered under (if any), so we can drop the
    /// item when that name is released even though the connection lives on.
    pub alias:           String,

    pub icon_rgba:       Vec<u8>,
    pub icon_w:          u32,
    pub icon_h:          u32,
    pub icon_name:       Option<String>,
    pub icon_theme_path: Option<String>,

    pub attention_icon_rgba:  Vec<u8>,
    pub attention_icon_w:     u32,
    pub attention_icon_h:     u32,
    pub attention_icon_name:  Option<String>,

    pub status:       TrayStatus,
    pub item_is_menu: bool,

    pub tooltip_title: String,

    pub menu_path:     Option<String>,
    pub menu_items:    Vec<MenuItem>,
    pub menu_revision: u32,
    pub menu_loaded:   bool,

    /// Bumped whenever pixel data changes; GUI uses this to detect stale textures.
    pub icon_rev: u32,
}

pub type TrayItems = Arc<Mutex<Vec<TrayIcon>>>;

/// Called whenever tray state changes so the GUI can redraw. Without this the
/// strip only updated when some unrelated input event happened to repaint it.
static REPAINT: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);

pub fn set_repaint_hook<F: Fn() + Send + Sync + 'static>(f: F) {
    if let Ok(mut g) = REPAINT.lock() { *g = Some(Arc::new(f)); }
}

fn notify() {
    let hook = REPAINT.lock().ok().and_then(|g| g.clone());
    if let Some(h) = hook { h(); }
}

/// Services currently registered through our watcher.
static REGISTERED: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub enum SniAction {
    Activate          { bus_name: String, obj_path: String },
    ContextMenu       { bus_name: String, obj_path: String, x: i32, y: i32 },
    Scroll            { bus_name: String, obj_path: String, delta: i32, orientation: String },
    MenuAboutToShow   { bus_name: String, menu_path: String },
    MenuEvent         { bus_name: String, menu_path: String, item_id: i32 },
    FetchMenu         { bus_name: String, menu_path: String, service_id: String },
}

pub struct SniHost {
    pub items:     TrayItems,
    pub action_tx: mpsc::Sender<SniAction>,
}

impl SniHost {
    pub fn new(config: &Config) -> Option<Self> {
        if !config.enable_system_tray { return None; }

        let items: TrayItems = Arc::new(Mutex::new(Vec::new()));
        let items_bg = Arc::clone(&items);
        let (action_tx, action_rx) = mpsc::channel();

        thread::spawn(move || {
            if let Err(e) = run_watcher(items_bg, action_rx) {
                eprintln!("SNI watcher: {e}");
            }
        });

        Some(SniHost { items, action_tx })
    }

    fn send(&self, action: SniAction) { let _ = self.action_tx.send(action); }

    pub fn activate(&self, bus_name: &str, obj_path: &str) {
        self.send(SniAction::Activate { bus_name: bus_name.into(), obj_path: obj_path.into() });
    }

    pub fn fetch_menu(&self, bus_name: &str, menu_path: &str, service_id: &str) {
        self.send(SniAction::FetchMenu {
            bus_name: bus_name.into(), menu_path: menu_path.into(), service_id: service_id.into(),
        });
    }

    pub fn scroll(&self, bus_name: &str, obj_path: &str, delta: i32, orientation: &str) {
        self.send(SniAction::Scroll {
            bus_name: bus_name.into(), obj_path: obj_path.into(), delta, orientation: orientation.into(),
        });
    }

    pub fn context_menu(&self, bus_name: &str, obj_path: &str, x: i32, y: i32) {
        self.send(SniAction::ContextMenu { bus_name: bus_name.into(), obj_path: obj_path.into(), x, y });
    }

    pub fn menu_about_to_show(&self, bus_name: &str, menu_path: &str) {
        self.send(SniAction::MenuAboutToShow { bus_name: bus_name.into(), menu_path: menu_path.into() });
    }

    pub fn menu_event(&self, bus_name: &str, menu_path: &str, item_id: i32) {
        self.send(SniAction::MenuEvent {
            bus_name: bus_name.into(), menu_path: menu_path.into(), item_id,
        });
    }
}

// ============================================================================
// D-Bus Watcher interface
// ============================================================================

struct Watcher {
    items:      TrayItems,
    /// Blocking connections used for the background fetch thread spawned
    /// below — separate from the `&zbus::Connection` the macro injects
    /// (that one's only used here for the signal emission, which has to
    /// stay on zbus's own async connection since signal emission is only
    /// ever generated as an `async fn`, interface-macro side).
    conns: Conns,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    // Still `async fn`: interface methods are always dispatched by zbus's
    // own internal executor (see module doc), regardless of `blocking-api`.
    // That executor runs itself on its own background thread already, so
    // this being `async` doesn't bring tokio (or any runtime *we* manage)
    // back into the picture — we just don't do any actual awaiting here
    // beyond the one cheap signal send, and hand the real work to a plain
    // `std::thread::spawn` immediately below.
    async fn register_status_notifier_item(
        &self,
        service: String,
        #[zbus(header)]     hdr:  zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
    ) {
        let sender = hdr.sender()
            .map(|s: &zbus::names::UniqueName| s.to_string())
            .unwrap_or_default();

        let full = if service.starts_with('/') {
            format!("{sender}{service}")
        } else if service.is_empty() {
            format!("{sender}/StatusNotifierItem")
        } else if service.contains('/') {
            service
        } else {
            format!("{service}/StatusNotifierItem")
        };

        {
            let mut reg = REGISTERED.lock().unwrap();
            if reg.contains(&full) { return; }
            reg.push(full.clone());
        }

        if let Ok(ctx) = zbus::object_server::SignalEmitter::new(conn, "/StatusNotifierWatcher") {
            let _ = Watcher::status_notifier_item_registered(&ctx, &full).await;
        }

        let items      = Arc::clone(&self.items);
        let conns      = self.conns.clone();
        thread::spawn(move || {
            // Apps often register a moment before their item is fully
            // exported; retry with backoff instead of giving up once.
            if !probe_service(&conns, &full, items) {
                if let Ok(mut r) = REGISTERED.lock() { r.retain(|s| s != &full); }
            }
        });
    }

    async fn register_status_notifier_host(&self, _service: String) {}

    #[zbus(property)] fn registered_status_notifier_items(&self) -> Vec<String> {
        REGISTERED.lock().unwrap().clone()
    }
    #[zbus(property)] fn is_status_notifier_host_registered(&self) -> bool { true }
    #[zbus(property)] fn protocol_version(&self) -> i32 { 0 }

    #[zbus(signal)]
    async fn status_notifier_item_registered(ctxt: &zbus::object_server::SignalEmitter<'_>, service: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn status_notifier_item_unregistered(ctxt: &zbus::object_server::SignalEmitter<'_>, service: &str) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn status_notifier_host_registered(ctxt: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

// ============================================================================
// Watcher startup
// ============================================================================

/// The two timeout tiers from the old `T_PROBE`/`T_FETCH` constants, now
/// expressed as per-connection defaults instead of per-call wrapping (see
/// module doc). `probe` is for speculative introspection of objects that
/// may not exist; `fetch` is for confirmed property/pixmap/menu fetches
/// (and general housekeeping calls, which aren't performance-critical
/// enough to need the tighter budget).
#[derive(Clone)]
struct Conns { probe: Connection, fetch: Connection }

/// Run `f` on its own thread and wait up to `dur` for it to finish.
/// Restores the aggregate-deadline behavior `tokio::time::timeout` gave the
/// two call sites that wrapped a *sequence* of D-Bus calls rather than one
/// (see module doc) — the spawned thread is not killed if the deadline is
/// missed, just no longer waited on; whatever it was doing (bounded anyway
/// by the per-connection `method_timeout`s) finishes in the background and
/// its result is discarded.
fn with_deadline<T, F>(dur: Duration, f: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || { let _ = tx.send(f()); });
    rx.recv_timeout(dur).ok()
}

fn run_watcher(items: TrayItems, action_rx: mpsc::Receiver<SniAction>) -> zbus::Result<()> {
    let conns = Conns {
        probe: ConnectionBuilder::session()?.method_timeout(T_PROBE).build()?,
        fetch: ConnectionBuilder::session()?.method_timeout(T_FETCH).build()?,
    };

    let watcher_conn = try_become_watcher(Arc::clone(&items), conns.clone());
    eprintln!("SNI: watcher {}", if watcher_conn.is_some() { "claimed" } else { "not claimed" });

    let host_name = format!("org.kde.StatusNotifierHost-{}", std::process::id());
    let _ = conns.fetch.request_name(host_name.as_str());

    if let Some(ref wc) = watcher_conn {
        if let Ok(ctx) = zbus::object_server::SignalEmitter::new(wc.inner(), "/StatusNotifierWatcher") {
            // Fire-and-forget, same as the original: spawn onto zbus's own
            // portable executor (works identically on any backend) rather
            // than blocking this thread on the send completing.
            wc.inner().executor().spawn(
                async move { let _ = Watcher::status_notifier_host_registered(&ctx).await; },
                "sni-host-registered",
            ).detach();
        }
    }

    // Harvest items already registered with any active watcher.
    for wname in WATCHER_NAMES {
        for service in query_watcher_items(&conns, wname) {
            let c = conns.clone(); let i = Arc::clone(&items);
            thread::spawn(move || { probe_service(&c, &service, i); });
        }
    }

    // Scan all unique bus names for SNI items not registered with any watcher.
    if let Ok(msg) = conns.fetch.call_method(
        Some("org.freedesktop.DBus"), "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"), "ListNames", &(),
    ) {
        let all_names: Vec<String> = msg.body().deserialize().unwrap_or_default();
        for name in all_names.into_iter().filter(|n| n.starts_with(':')) {
            let c = conns.clone(); let i = Arc::clone(&items);
            thread::spawn(move || { scan_one_bus_name_with_retries(&c, &name, i); });
        }
    }

    // Watch StatusNotifierItemRegistered signals from all active watchers.
    // One thread per watcher name, blocking-iterating its own match rule —
    // replaces the old merged `futures::stream::select`.
    for wname in WATCHER_NAMES {
        let rule = match zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(*wname).ok()
            .and_then(|b| b.interface("org.kde.StatusNotifierWatcher").ok())
            .and_then(|b| b.member("StatusNotifierItemRegistered").ok())
            .map(|b| b.build())
        {
            Some(r) => r,
            None    => continue,
        };
        if let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conns.fetch, None) {
            let c = conns.clone(); let i = Arc::clone(&items);
            thread::spawn(move || {
                for msg in iter {
                    let Ok(msg) = msg else { continue };
                    if let Ok(service) = msg.body().deserialize::<String>() {
                        let c2 = c.clone(); let i2 = Arc::clone(&i);
                        thread::spawn(move || { probe_service(&c2, &service, i2); });
                    }
                }
            });
        }
    }

    // Global listener for item/menu change signals (replaces per-item threads).
    start_signal_listener(&conns, Arc::clone(&items));

    // Watch for bus names appearing/vanishing.
    {
        let dbus = zbus::blocking::fdo::DBusProxy::new(&conns.fetch)?;
        let iter = dbus.receive_name_owner_changed()?;
        let items_w = Arc::clone(&items);
        let conns_w = conns.clone();
        let wconn   = watcher_conn.clone();
        thread::spawn(move || {
            for sig in iter {
                let Ok(args) = sig.args() else { continue };
                let name = args.name().to_string();
                if args.new_owner().is_some() {
                    if name.starts_with(':') {
                        let c = conns_w.clone(); let i = Arc::clone(&items_w);
                        thread::spawn(move || { scan_one_bus_name_with_retries(&c, &name, i); });
                    }
                } else {
                    let prefix = format!("{name}/");
                    let mut gone_aliases: Vec<String> = Vec::new();
                    let removed = {
                        let mut locked = items_w.lock().unwrap();
                        let before = locked.len();
                        locked.retain(|i| {
                            let hit = i.bus_name == name || i.alias == name || i.id.starts_with(&prefix);
                            if hit && !i.alias.is_empty() { gone_aliases.push(i.alias.clone()); }
                            !hit
                        });
                        before != locked.len()
                    };
                    // Forget the registration so a restarted app can register again.
                    let mut dropped: Vec<String> = Vec::new();
                    if let Ok(mut reg) = REGISTERED.lock() {
                        reg.retain(|s| {
                            let hit = *s == name || s.starts_with(&prefix)
                                || gone_aliases.iter().any(|a| s.starts_with(&format!("{a}/")));
                            if hit { dropped.push(s.clone()); }
                            !hit
                        });
                    }
                    if let Some(wc) = &wconn {
                        for svc in dropped {
                            if let Ok(ctx) = zbus::object_server::SignalEmitter::new(wc.inner(), "/StatusNotifierWatcher") {
                                wc.inner().executor().spawn(
                                    async move { let _ = Watcher::status_notifier_item_unregistered(&ctx, &svc).await; },
                                    "sni-item-unregistered",
                                ).detach();
                            }
                        }
                    }
                    if removed { notify(); }
                }
            }
        });
    }

    // Action handler — blocks this thread (the one `run_watcher` itself
    // runs on) on the channel forever, which also replaces the old
    // `loop { sleep(60s) }` keepalive: no need for a separate idle loop
    // when the thread's natural blocking point already keeps it alive.
    while let Ok(action) = action_rx.recv() {
        handle_action(&conns.fetch, action, Arc::clone(&items));
    }
    Ok(())
}

fn handle_action(conn: &Connection, action: SniAction, items: TrayItems) {
    match action {
        SniAction::Activate { bus_name, obj_path } => {
            let _ = conn.call_method(
                Some(bus_name.as_str()), obj_path.as_str(),
                Some("org.kde.StatusNotifierItem"), "Activate", &(0i32, 0i32),
            );
        }
        SniAction::ContextMenu { bus_name, obj_path, x, y } => {
            let _ = conn.call_method(
                Some(bus_name.as_str()), obj_path.as_str(),
                Some("org.kde.StatusNotifierItem"), "ContextMenu", &(x, y),
            );
        }
        SniAction::Scroll { bus_name, obj_path, delta, orientation } => {
            let _ = conn.call_method(
                Some(bus_name.as_str()), obj_path.as_str(),
                Some("org.kde.StatusNotifierItem"), "Scroll", &(delta, orientation.as_str()),
            );
        }
        SniAction::MenuAboutToShow { bus_name, menu_path } => {
            let _ = conn.call_method(
                Some(bus_name.as_str()), menu_path.as_str(),
                Some("com.canonical.dbusmenu"), "AboutToShow", &(0i32,),
            );
        }
        SniAction::MenuEvent { bus_name, menu_path, item_id } => {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default().as_secs() as u32;
            let data = zbus::zvariant::Value::I32(0);
            let _ = conn.call_method(
                Some(bus_name.as_str()), menu_path.as_str(),
                Some("com.canonical.dbusmenu"), "Event",
                &(item_id, "clicked", &data, ts),
            );
        }
        SniAction::FetchMenu { bus_name, menu_path, service_id } => {
            let items2 = Arc::clone(&items);
            let conn2  = conn.clone();
            thread::spawn(move || {
                fetch_menu_internal(&conn2, &bus_name, &menu_path, &service_id, items2);
            });
        }
    }
}

// ============================================================================
// Watcher helpers
// ============================================================================

/// Building + claiming the watcher name can hang (e.g. a defunct owner
/// still holding it); `with_deadline` restores the original's "give up
/// after T_FETCH" guarantee around the whole build sequence, not just one
/// call within it.
fn try_become_watcher(items: TrayItems, conns: Conns) -> Option<Connection> {
    with_deadline(T_FETCH, move || {
        let watcher = Watcher { items, conns };
        let conn = ConnectionBuilder::session().ok()?
            .name("org.kde.StatusNotifierWatcher").ok()?
            .serve_at("/StatusNotifierWatcher", watcher).ok()?
            .build().ok()?;
        let _ = conn.request_name("org.freedesktop.StatusNotifierWatcher");
        Some(conn)
    }).flatten()
}

fn query_watcher_items(conns: &Conns, watcher_name: &str) -> Vec<String> {
    let msg = match conns.fetch.call_method(
        Some(watcher_name), "/StatusNotifierWatcher",
        Some("org.freedesktop.DBus.Properties"), "Get",
        &("org.kde.StatusNotifierWatcher", "RegisteredStatusNotifierItems"),
    ) { Ok(m) => m, Err(_) => return Vec::new() };

    use zbus::zvariant::Value;
    let outer: zbus::zvariant::OwnedValue = match msg.body().deserialize() {
        Ok(v) => v, Err(_) => return Vec::new(),
    };
    let extract = |a: &zbus::zvariant::Array| -> Vec<String> {
        a.inner().iter().filter_map(|v| {
            if let Value::Str(s) = v { Some(s.to_string()) } else { None }
        }).collect()
    };
    match &*outer {
        Value::Value(inner) => match inner.as_ref() { Value::Array(a) => extract(a), _ => Vec::new() },
        Value::Array(a)     => extract(a),
        _                   => Vec::new(),
    }
}

fn err_is_unknown_object(e: &zbus::Error) -> bool {
    let s = e.to_string();
    s.contains("UnknownObject")
        || s.contains("Unknown object")
        || s.contains("No such object path")
        || s.contains("does not exist at path")
        || (s.contains("No such interface") && s.contains("DBus.Properties"))
        || (s.contains("no such interface") && s.contains("DBus.Properties"))
}

/// Interface/node attributes may use either quote style depending on the
/// D-Bus library that generated the XML.
fn xml_has_interface(xml: &str, name: &str) -> bool {
    xml.contains(&format!("<interface name=\"{name}\""))
        || xml.contains(&format!("<interface name='{name}'"))
}

fn xml_has_sni_interface(xml: &str) -> bool {
    SNI_INTERFACES.iter().any(|n| xml_has_interface(xml, n))
}

fn xml_has_properties_interface(xml: &str) -> bool {
    xml_has_interface(xml, "org.freedesktop.DBus.Properties")
}

fn xml_child_names(xml: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find("<node name=") {
        rest = &rest[pos + "<node name=".len()..];
        let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else { continue };
        let inner = &rest[1..];
        let Some(end) = inner.find(q) else { break };
        let name = &inner[..end];
        if !name.is_empty() && !name.starts_with('/') { names.push(name.to_string()); }
        rest = &inner[end..];
    }
    names
}

/// Returns Ok(Some(xml)) on success, Ok(None) when Introspectable is absent
/// (caller should proceed), Err(()) on timeout / unknown object (caller should abort).
/// Runs on `conns.probe` — this is exactly the speculative "does this even
/// exist" call the tighter timeout tier exists for.
fn try_introspect(conns: &Conns, bus: &str, path: &str) -> Result<Option<String>, ()> {
    match conns.probe.call_method(
        Some(bus), path, Some("org.freedesktop.DBus.Introspectable"), "Introspect", &(),
    ) {
        Err(e) if err_is_unknown_object(&e) => Err(()),
        Err(_)      => Ok(None),
        Ok(msg)     => Ok(msg.body().deserialize::<String>().ok().filter(|s| !s.is_empty())),
    }
}

/// Introspect and return XML, or None on any error/absence.
fn introspect_xml(conns: &Conns, bus: &str, path: &str) -> Option<String> {
    try_introspect(conns, bus, path).ok().flatten()
}

fn scan_one_bus_name(conns: &Conns, bus_name: &str, items: TrayItems) {
    let mut found_any = false;

    // Pass 1: Ayatana / libappindicator.
    if let Some(xml) = introspect_xml(conns, bus_name, "/org/ayatana/NotificationItem") {
        if xml_has_sni_interface(&xml) {
            let svc = format!("{bus_name}/org/ayatana/NotificationItem");
            if fetch_and_watch(conns, &svc, "", Arc::clone(&items)) { found_any = true; }
        }
        for child in xml_child_names(&xml) {
            let svc = format!("{bus_name}/org/ayatana/NotificationItem/{child}");
            if fetch_and_watch(conns, &svc, "", Arc::clone(&items)) { found_any = true; }
        }
    }

    // Pass 2: well-known SNI paths.
    for path in SNI_PATHS {
        let should_probe = match try_introspect(conns, bus_name, path) {
            Err(())       => false,
            Ok(None)      => true,
            Ok(Some(xml)) => xml.is_empty() || xml_has_sni_interface(&xml) || xml_has_properties_interface(&xml),
        };
        if should_probe {
            let svc = format!("{bus_name}{path}");
            if fetch_and_watch(conns, &svc, "", Arc::clone(&items)) { found_any = true; }
        }
    }

    // Pass 3: deep introspect fallback.
    if !found_any {
        if let Some(found_path) = introspect_find_sni_path(conns, bus_name) {
            let svc = format!("{bus_name}{found_path}");
            fetch_and_watch(conns, &svc, "", Arc::clone(&items));
        }
    }
}

/// Like `scan_one_bus_name`, but retries a couple more times with backoff before
/// giving up. A process showing up on `ListNames`/`NameOwnerChanged` and that same
/// process finishing construction of its StatusNotifierItem object are two distinct
/// moments -- plenty of GTK and Electron-based tray icons connect to the session bus
/// well before their tray icon is actually ready. Probing only once, immediately when
/// the connection appears, can run before the item exists and never gets reconsidered
/// again. Re-probing shortly after catches these "late" icons; we stop as soon as the
/// bus name has a known item so already-ready apps incur no extra delay or work.
fn scan_one_bus_name_with_retries(conns: &Conns, bus_name: &str, items: TrayItems) {
    scan_one_bus_name(conns, bus_name, Arc::clone(&items));
    for delay_ms in [600u64, 2000] {
        if items.lock().unwrap().iter().any(|i| i.bus_name == bus_name) { return; }
        thread::sleep(Duration::from_millis(delay_ms));
        scan_one_bus_name(conns, bus_name, Arc::clone(&items));
    }
}

fn introspect_find_sni_path(conns: &Conns, bus_name: &str) -> Option<String> {
    const ROOTS: &[&str] = &[
        "/StatusNotifierItem", "/org/ayatana/NotificationItem",
        "/org/kde/StatusNotifierItem", "/org", "/",
    ];
    for root in ROOTS {
        let xml = introspect_xml(conns, bus_name, root)?;
        if xml_has_sni_interface(&xml) { return Some(root.to_string()); }

        for child in xml_child_names(&xml) {
            let child_path = if *root == "/" { format!("/{child}") } else { format!("{root}/{child}") };
            if let Some(cxml) = introspect_xml(conns, bus_name, &child_path) {
                if xml_has_sni_interface(&cxml) { return Some(child_path); }
                for grandchild in xml_child_names(&cxml) {
                    let gpath = format!("{child_path}/{grandchild}");
                    if let Some(gxml) = introspect_xml(conns, bus_name, &gpath) {
                        if xml_has_sni_interface(&gxml) { return Some(gpath); }
                    }
                }
            }
        }
    }
    None
}

/// Probe a registered service, retrying with backoff: an app can register
/// before it has finished exporting its item or filling in its properties.
fn probe_service(conns: &Conns, service: &str, items: TrayItems) -> bool {
    for delay_ms in [0u64, 500, 1500, 3500, 7000] {
        if delay_ms > 0 { thread::sleep(Duration::from_millis(delay_ms)); }
        if probe_service_once(conns, service, Arc::clone(&items)) { return true; }
    }
    false
}

fn probe_service_once(conns: &Conns, service: &str, items: TrayItems) -> bool {
    let (bus_name, obj_path) = split_service(service);
    let alias = if bus_name.starts_with(':') { String::new() } else { bus_name.to_string() };
    let unique = if bus_name.starts_with(':') {
        bus_name.to_string()
    } else {
        match resolve_unique_name(conns, bus_name) { Some(u) => u, None => return false }
    };
    let canonical = format!("{unique}{obj_path}");

    // The whole sequence of calls is capped at T_FETCH, not just each call.
    let (c, i, svc, al) = (conns.clone(), Arc::clone(&items), canonical, alias.clone());
    let ok = with_deadline(T_FETCH, move || fetch_and_watch(&c, &svc, &al, i)).unwrap_or(false);
    if ok { return true; }

    if let Some(p) = introspect_find_sni_path(conns, &unique) {
        let found = format!("{unique}{p}");
        let (c, i) = (conns.clone(), Arc::clone(&items));
        return with_deadline(T_FETCH, move || fetch_and_watch(&c, &found, &alias, i)).unwrap_or(false);
    }
    false
}

// ============================================================================
// Icon fetching + per-item signal watcher
// ============================================================================

fn fetch_and_watch(conns: &Conns, service: &str, alias: &str, items: TrayItems) -> bool {
    fetch_icon(conns, service, alias, items)
}

enum Refresh { Icon(String), Menu(String) }

/// One listener for every item: signals always carry the sender's unique
/// name, so a handful of match rules (no per-item threads, no leaks when
/// items vanish) is enough. Bursts are coalesced before refetching.
fn start_signal_listener(conns: &Conns, items: TrayItems) {
    use zbus::message::Type;
    let (tx, rx) = mpsc::channel::<Refresh>();

    // (rule, is_menu)
    let mut rules: Vec<(zbus::MatchRule<'static>, bool)> = Vec::new();
    for iface in SNI_INTERFACES {
        if let Ok(b) = zbus::MatchRule::builder().msg_type(Type::Signal).interface(*iface) {
            rules.push((b.build(), false));
        }
        let props = zbus::MatchRule::builder().msg_type(Type::Signal)
            .interface("org.freedesktop.DBus.Properties").ok()
            .and_then(|b| b.member("PropertiesChanged").ok())
            .and_then(|b| b.arg(0, *iface).ok());
        if let Some(b) = props { rules.push((b.build(), false)); }
    }
    for member in ["LayoutUpdated", "ItemsPropertiesUpdated"] {
        let r = zbus::MatchRule::builder().msg_type(Type::Signal)
            .interface("com.canonical.dbusmenu").ok()
            .and_then(|b| b.member(member).ok());
        if let Some(b) = r { rules.push((b.build(), true)); }
    }

    for (rule, is_menu) in rules {
        let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &conns.fetch, Some(256)) else { continue };
        let (tx, items) = (tx.clone(), Arc::clone(&items));
        thread::spawn(move || {
            for msg in iter {
                let Ok(msg) = msg else { continue };
                let hdr = msg.header();
                let Some(sender) = hdr.sender().map(|s| s.to_string()) else { continue };
                let path   = hdr.path().map(|p| p.to_string()).unwrap_or_default();
                let member = hdr.member().map(|m| m.to_string()).unwrap_or_default();
                // Item-interface signals: only the New* family matters.
                if !is_menu && member != "PropertiesChanged" && !member.starts_with("New") { continue; }

                let target = {
                    let locked = items.lock().unwrap();
                    let mut mine = locked.iter().filter(|i| i.bus_name == sender);
                    if is_menu {
                        mine.find(|i| i.menu_loaded && i.menu_path.as_deref() == Some(path.as_str()))
                            .map(|i| i.id.clone())
                    } else {
                        let all: Vec<&TrayIcon> = mine.collect();
                        all.iter().find(|i| i.obj_path == path).or_else(|| all.first()).map(|i| i.id.clone())
                    }
                };
                if let Some(id) = target {
                    let _ = tx.send(if is_menu { Refresh::Menu(id) } else { Refresh::Icon(id) });
                }
            }
        });
    }
    drop(tx);

    let (conns, items) = (conns.clone(), items);
    thread::spawn(move || {
        while let Ok(first) = rx.recv() {
            let mut batch: Vec<(bool, String)> = Vec::new();
            let mut add = |r: Refresh| {
                let k = match r { Refresh::Icon(i) => (false, i), Refresh::Menu(i) => (true, i) };
                if !batch.contains(&k) { batch.push(k); }
            };
            add(first);
            thread::sleep(Duration::from_millis(60));
            while let Ok(n) = rx.try_recv() { add(n); }
            for (is_menu, id) in batch {
                let (c, i) = (conns.clone(), Arc::clone(&items));
                thread::spawn(move || {
                    if is_menu {
                        let info = i.lock().unwrap().iter().find(|t| t.id == id)
                            .and_then(|t| t.menu_path.clone().map(|p| (t.bus_name.clone(), p)));
                        if let Some((bus, path)) = info { fetch_menu_internal(&c.fetch, &bus, &path, &id, i); }
                    } else {
                        fetch_icon(&c, &id, "", i);
                    }
                });
            }
        }
    });
}

// ============================================================================
// Core icon fetching
// ============================================================================

type PropMap = HashMap<String, zbus::zvariant::OwnedValue>;

/// Always the fast probe tier: this just asks the bus daemon itself
/// (`org.freedesktop.DBus`) who owns a name, never the (possibly slow or
/// unresponsive) target application.
fn resolve_unique_name(conns: &Conns, name: &str) -> Option<String> {
    let dbus = zbus::blocking::fdo::DBusProxy::new(&conns.probe).ok()?;
    dbus.get_name_owner(name.try_into().ok()?).ok().map(|n| n.to_string())
}

/// Some items omit `Id` (or leave it empty) but are otherwise fine; accept
/// anything that carries at least one icon/title property.
fn looks_like_item(map: &PropMap) -> bool {
    ["Id", "IconName", "IconPixmap", "AttentionIconName", "Title", "Category"]
        .iter().any(|k| map.contains_key(*k))
}

/// Try GetAll with each known interface, then unfiltered, then no-args.
/// Returns the first PropMap containing the mandatory "Id" key.
fn fetch_props(conns: &Conns, bus: &str, path: &str) -> PropMap {
    for iface in SNI_INTERFACES {
        if let Ok(m) = conns.fetch.call_method(
            Some(bus), path, Some("org.freedesktop.DBus.Properties"), "GetAll", &(iface,),
        ) {
            let map: PropMap = m.body().deserialize().unwrap_or_default();
            if looks_like_item(&map) { return map; }
        }
    }
    if let Ok(m) = conns.fetch.call_method(
        Some(bus), path, Some("org.freedesktop.DBus.Properties"), "GetAll", &("",),
    ) {
        let map: PropMap = m.body().deserialize().unwrap_or_default();
        if looks_like_item(&map) { return map; }
    }
    if let Ok(m) = conns.fetch.call_method(
        Some(bus), path, Some("org.freedesktop.DBus.Properties"), "GetAll", &(),
    ) {
        let map: PropMap = m.body().deserialize().unwrap_or_default();
        if looks_like_item(&map) { return map; }
    }
    PropMap::new()
}

/// Last-resort: fetch each property individually.
fn fetch_props_individually(conns: &Conns, bus: &str, path: &str) -> PropMap {
    use zbus::zvariant::Value;
    const PROPS: &[&str] = &[
        "Id", "Category", "Status", "Title",
        "IconName", "IconThemePath", "IconPixmap",
        "AttentionIconName", "AttentionIconThemePath", "AttentionIconPixmap",
        "OverlayIconName", "OverlayIconPixmap", "ToolTip", "ItemIsMenu", "Menu",
    ];

    for iface in SNI_INTERFACES {
        // The interface exists if any of these basic properties can be read.
        let reachable = ["Id", "IconName", "IconPixmap", "Title"].iter().any(|p| {
            conns.fetch.call_method(
                Some(bus), path, Some("org.freedesktop.DBus.Properties"), "Get", &(iface, *p),
            ).is_ok()
        });
        if !reachable { continue; }

        let mut map = PropMap::new();
        for prop in PROPS.iter() {
            let Ok(msg) = conns.fetch.call_method(
                Some(bus), path, Some("org.freedesktop.DBus.Properties"), "Get", &(iface, prop),
            ) else { continue };
            let Ok(val): Result<zbus::zvariant::OwnedValue, _> = msg.body().deserialize() else { continue };
            let inner = match &*val {
                Value::Value(v) => zbus::zvariant::OwnedValue::try_from(v.as_ref()).ok(),
                _               => Some(val),
            };
            if let Some(inner) = inner { map.insert(prop.to_string(), inner); }
        }
        return map;
    }
    PropMap::new()
}

fn fetch_icon(conns: &Conns, service: &str, alias_in: &str, items: TrayItems) -> bool {
    let (bus_name, obj_path) = split_service(service);
    let effective_bus = if bus_name.starts_with(':') {
        bus_name.to_string()
    } else {
        resolve_unique_name(conns, bus_name).unwrap_or_else(|| bus_name.to_string())
    };
    let bus = effective_bus.as_str();
    let alias = if !alias_in.is_empty() { alias_in.to_string() }
        else if !bus_name.starts_with(':') { bus_name.to_string() }
        else { String::new() };
    // One identity per (connection, path) however the item was discovered,
    // so the watcher and the bus scan can't produce duplicate icons.
    let canon = format!("{bus}{obj_path}");

    match try_introspect(conns, bus, obj_path) {
        Err(())       => return false,
        Ok(Some(xml)) if !xml.is_empty() && !xml_has_sni_interface(&xml) && !xml_has_properties_interface(&xml) => return false,
        _             => {}
    }

    let mut all = fetch_props(conns, bus, obj_path);
    if all.is_empty() { all = fetch_props_individually(conns, bus, obj_path); }
    if all.is_empty() { return false; }

    let id_str = prop_str(&all, "Id").filter(|s| !s.is_empty())
        .or_else(|| prop_str(&all, "Title").filter(|s| !s.is_empty()))
        .unwrap_or_else(|| canon.clone());

    let status = match prop_str(&all, "Status").as_deref() {
        Some("Passive")        => TrayStatus::Passive,
        Some("NeedsAttention") => TrayStatus::NeedsAttention,
        _                      => TrayStatus::Active,
    };
    let tooltip_title = parse_tooltip(&all).unwrap_or_else(|| {
        prop_str(&all, "Title").filter(|s| !s.is_empty()).unwrap_or(id_str.clone())
    });

    let (icon_w, icon_h, icon_rgba)                               = unpack_pixmap(all.get("IconPixmap"));
    let (attention_icon_w, attention_icon_h, attention_icon_rgba) = unpack_pixmap(all.get("AttentionIconPixmap"));

    let new_icon = TrayIcon {
        id:       canon.clone(),
        bus_name: bus.to_string(),
        obj_path: obj_path.to_string(),
        alias:    alias.clone(),
        icon_rgba, icon_w, icon_h,
        icon_name:            prop_str(&all, "IconName").filter(|s| !s.is_empty()),
        icon_theme_path:      prop_str(&all, "IconThemePath").filter(|s| !s.is_empty()),
        attention_icon_rgba, attention_icon_w, attention_icon_h,
        attention_icon_name:  prop_str(&all, "AttentionIconName").filter(|s| !s.is_empty()),
        status,
        item_is_menu: prop_bool(&all, "ItemIsMenu"),
        tooltip_title,
        menu_path:     prop_obj_path(&all, "Menu"),
        menu_items:    Vec::new(),
        menu_revision: 0,
        menu_loaded:   false,
        icon_rev:      0,
    };

    let mut locked = items.lock().unwrap();
    if let Some(existing) = locked.iter_mut().find(|i| i.id == new_icon.id) {
        let changed = existing.icon_rgba != new_icon.icon_rgba
            || existing.attention_icon_rgba != new_icon.attention_icon_rgba;
        let new_rev = if changed { existing.icon_rev.wrapping_add(1) } else { existing.icon_rev };
        let (menu_items, menu_revision, menu_loaded) =
            (existing.menu_items.clone(), existing.menu_revision, existing.menu_loaded);
        let keep_alias = if new_icon.alias.is_empty() { existing.alias.clone() } else { new_icon.alias.clone() };
        *existing = new_icon;
        existing.alias         = keep_alias;
        existing.icon_rev      = new_rev;
        existing.menu_items    = menu_items;
        existing.menu_revision = menu_revision;
        existing.menu_loaded   = menu_loaded;
    } else {
        locked.push(new_icon);
    }
    drop(locked);
    notify();
    true
}

// ============================================================================
// DBusMenu fetching
// ============================================================================

fn fetch_menu_internal(
    conn: &Connection, bus_name: &str, menu_path: &str, service_id: &str, items: TrayItems,
) {
    let result = conn.call_method(
        Some(bus_name), menu_path,
        Some("com.canonical.dbusmenu"), "GetLayout",
        &(0i32, -1i32, Vec::<String>::new()),
    );
    let msg = match result {
        Ok(m) => m,
        _     => { mark_menu_loaded(&items, service_id); return; }
    };

    type MenuNodeRaw = (i32, HashMap<String, zbus::zvariant::OwnedValue>, Vec<zbus::zvariant::OwnedValue>);
    let (revision, root_node): (u32, MenuNodeRaw) = match msg.body().deserialize() {
        Ok(v) => v, Err(_) => { mark_menu_loaded(&items, service_id); return; }
    };

    let menu_items = parse_menu_items(&root_node.2);
    let mut locked = items.lock().unwrap();
    if let Some(icon) = locked.iter_mut().find(|i| i.id == service_id) {
        icon.menu_items    = menu_items;
        icon.menu_revision = revision;
        icon.menu_loaded   = true;
    }
    drop(locked);
    notify();
}

fn mark_menu_loaded(items: &TrayItems, service_id: &str) {
    if let Some(icon) = items.lock().unwrap().iter_mut().find(|i| i.id == service_id) {
        icon.menu_loaded = true;
    }
    notify();
}

fn parse_menu_items(children: &[zbus::zvariant::OwnedValue]) -> Vec<MenuItem> {
    use zbus::zvariant::Value;
    let mut items = Vec::new();

    for child_val in children {
        let inner: &Value = match &**child_val { Value::Value(b) => b.as_ref(), other => other };
        let fields = match inner { Value::Structure(s) => s.fields(), _ => continue };
        if fields.len() < 3 { continue; }
        let id = match &fields[0] { Value::I32(v) => *v, _ => continue };

        let props: HashMap<String, zbus::zvariant::OwnedValue> = match &fields[1] {
            Value::Dict(d) => d.iter().filter_map(|(k, v)| {
                let key = match k { Value::Str(s) => s.to_string(), _ => return None };
                Some((key, zbus::zvariant::OwnedValue::try_from(v).ok()?))
            }).collect(),
            _ => HashMap::new(),
        };

        let prop = |k: &str| -> Option<String> { props.get(k).and_then(|v| string_from_value(&**v)) };

        let visible = prop("visible").map(|v| v != "false").unwrap_or(true);
        if !visible { continue; }

        let children_nested: Vec<zbus::zvariant::OwnedValue> = match &fields[2] {
            Value::Array(a) => a.inner().iter()
                .filter_map(|v| zbus::zvariant::OwnedValue::try_from(v).ok()).collect(),
            _ => Vec::new(),
        };

        items.push(MenuItem {
            id,
            label:        prop("label").unwrap_or_default().replace('_', ""),
            enabled:      prop("enabled").map(|v| v != "false").unwrap_or(true),
            is_separator: prop("type").map(|t| t == "separator").unwrap_or(false),
            toggle_type:  match prop("toggle-type").as_deref() {
                Some("checkmark") => ToggleType::Checkmark,
                Some("radio")     => ToggleType::Radio,
                _                 => ToggleType::None,
            },
            toggle_state: prop("toggle-state").and_then(|s| s.parse().ok()).unwrap_or(-1),
            children:     parse_menu_items(&children_nested),
        });
    }
    items
}

fn string_from_value(v: &zbus::zvariant::Value) -> Option<String> {
    use zbus::zvariant::Value;
    match v {
        Value::Value(inner) => string_from_value(inner),
        Value::Str(s)       => Some(s.to_string()),
        Value::Bool(b)      => Some(b.to_string()),
        Value::I32(n)       => Some(n.to_string()),
        Value::U32(n)       => Some(n.to_string()),
        _                   => None,
    }
}

// ============================================================================
// PropMap helpers
// ============================================================================

fn prop_str(map: &PropMap, key: &str) -> Option<String> {
    use zbus::zvariant::Value;
    match &**map.get(key)? {
        Value::Str(s)   => Some(s.to_string()),
        Value::Value(v) => if let Value::Str(s) = v.as_ref() { Some(s.to_string()) } else { None },
        _               => None,
    }
}

fn prop_obj_path(map: &PropMap, key: &str) -> Option<String> {
    use zbus::zvariant::Value;
    match &**map.get(key)? {
        Value::ObjectPath(p) => {
            let s = p.as_str();
            if s == "/" || s.is_empty() { None } else { Some(s.to_string()) }
        }
        Value::Str(s) if !s.is_empty() && s != "/" => Some(s.to_string()),
        _ => None,
    }
}

fn prop_bool(map: &PropMap, key: &str) -> bool {
    use zbus::zvariant::Value;
    match map.get(key).map(|v| &**v) {
        Some(Value::Bool(b))  => *b,
        Some(Value::Value(v)) => matches!(v.as_ref(), Value::Bool(true)),
        _                     => false,
    }
}

fn parse_tooltip(map: &PropMap) -> Option<String> {
    use zbus::zvariant::Value;
    let raw = map.get("ToolTip")?;
    // Peel off variant wrapper if present, keeping a reference into raw.
    let deref: &Value = match &**raw { Value::Value(v) => v.as_ref(), other => other };
    let fields = match deref { Value::Structure(s) => s.fields(), _ => return None };
    if fields.len() < 4 { return None; }
    let title = match &fields[2] { Value::Str(s) => s.to_string(), _ => String::new() };
    if title.is_empty() { return None; }
    Some(title)
}

fn parse_icon_pixmap(val: &zbus::zvariant::OwnedValue) -> Option<(u32, u32, Vec<u8>)> {
    use zbus::zvariant::Value;
    let arr = match &**val { Value::Array(a) => a, _ => return None };
    let mut best: Option<(u32, u32, Vec<u8>)> = None;

    for item in arr.inner() {
        let fields = match item { Value::Structure(s) => s.fields(), _ => continue };
        if fields.len() < 3 { continue; }
        let w = match &fields[0] { Value::I32(v) => *v as u32, _ => continue };
        let h = match &fields[1] { Value::I32(v) => *v as u32, _ => continue };
        let raw: Vec<u8> = match &fields[2] {
            Value::Array(a) => a.inner().iter()
                .filter_map(|b| if let Value::U8(b) = b { Some(*b) } else { None }).collect(),
            _ => continue,
        };
        if raw.is_empty() || w == 0 || h == 0 { continue; }
        let area = w * h;
        if best.as_ref().map_or(true, |&(bw, bh, _)| area > bw * bh) {
            best = Some((w, h, argb_to_rgba(&raw)));
        }
    }
    best
}

fn unpack_pixmap(val: Option<&zbus::zvariant::OwnedValue>) -> (u32, u32, Vec<u8>) {
    val.and_then(parse_icon_pixmap).unwrap_or((0, 0, Vec::new()))
}

/// Convert ARGB32 (big-endian, as spec'd by SNI) to RGBA (as expected by the painter).
/// Called once per pixmap in `parse_icon_pixmap`; do NOT call again in the GUI.
pub fn argb_to_rgba(argb: &[u8]) -> Vec<u8> {
    argb.chunks_exact(4).flat_map(|c| [c[1], c[2], c[3], c[0]]).collect()
}

// ============================================================================
// Misc
// ============================================================================

fn split_service(service: &str) -> (&str, &str) {
    match service.find('/') {
        Some(pos) => (&service[..pos], &service[pos..]),
        None      => (service, "/StatusNotifierItem"),
    }
}

#[cfg(test)]
mod integration {
    //! Needs a session bus + dbus-next: run via
    //! `dbus-run-session -- cargo test sni_integration -- --ignored --nocapture`
    //! with SNI_FAKE=/path/to/fake_sni.py.
    use super::*;
    use std::process::{Child, Command};

    fn spawn(script: &str, mode: &str, id: &str) -> Child {
        Command::new("python3").args([script, mode, id]).spawn().unwrap()
    }
    fn wait<F: Fn(&[TrayIcon]) -> bool>(items: &TrayItems, secs: u64, f: F) -> bool {
        let end = std::time::Instant::now() + Duration::from_secs(secs);
        while std::time::Instant::now() < end {
            if f(&items.lock().unwrap()) { return true; }
            thread::sleep(Duration::from_millis(100));
        }
        false
    }
    fn ids(items: &TrayItems) -> Vec<String> {
        items.lock().unwrap().iter().map(|i| i.tooltip_title.clone()).collect()
    }

    #[test]
    #[ignore]
    fn sni_integration() {
        let script = std::env::var("SNI_FAKE").expect("SNI_FAKE");
        let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let r2 = Arc::clone(&repaints);
        set_repaint_hook(move || { r2.fetch_add(1, std::sync::atomic::Ordering::SeqCst); });

        // Item that exists before the watcher and never registers.
        let mut pre = spawn(&script, "unregistered", "pre");
        thread::sleep(Duration::from_millis(1500));

        let items: TrayItems = Arc::new(Mutex::new(Vec::new()));
        let (items_bg, (_tx, rx)) = (Arc::clone(&items), mpsc::channel::<SniAction>());
        thread::spawn(move || { let _ = run_watcher(items_bg, rx); });

        assert!(wait(&items, 8, |v| v.iter().any(|i| i.tooltip_title == "T-pre")), "pre-existing: {:?}", ids(&items));

        let mut wk   = spawn(&script, "wellknown", "wk");
        let mut path = spawn(&script, "path", "pa");
        let mut late = spawn(&script, "late", "late");
        let mut emit = spawn(&script, "emit", "emit");
        assert!(wait(&items, 15, |v| v.len() == 5), "expected 5 items, got {:?}", ids(&items));
        {
            let v = items.lock().unwrap();
            let mut seen: Vec<&String> = v.iter().map(|i| &i.id).collect();
            seen.sort(); seen.dedup();
            assert_eq!(seen.len(), 5, "duplicate ids");
            assert!(v.iter().all(|i| i.icon_w == 2 && !i.icon_rgba.is_empty()));
        }
        // NewIcon signal -> refreshed icon_name.
        assert!(wait(&items, 10, |v| v.iter().any(|i| i.tooltip_title == "T-emit" && i.icon_name.as_deref() == Some("icon-b"))),
                "NewIcon not applied");
        assert!(repaints.load(std::sync::atomic::Ordering::SeqCst) > 5, "repaint hook not firing");

        // App exit removes the item (and its registration), restart re-adds it.
        wk.kill().unwrap(); let _ = wk.wait();
        assert!(wait(&items, 8, |v| !v.iter().any(|i| i.tooltip_title == "T-wk")), "item not removed");
        let mut wk2 = spawn(&script, "wellknown", "wk");
        assert!(wait(&items, 10, |v| v.iter().any(|i| i.tooltip_title == "T-wk")), "restart not re-added");

        for c in [&mut pre, &mut path, &mut late, &mut emit, &mut wk2] { let _ = c.kill(); }
    }
}
