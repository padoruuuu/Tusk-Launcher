//! Wayland glue: one wlr-layer-shell surface drawn into `wl_shm` buffers.
//! Everything visual lives in `gui.rs`; this file only moves pixels and events.

use std::{error::Error, sync::Arc, time::Duration};

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_relative_pointer, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer,
    delegate_registry, delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            ping::make_ping,
            timer::{TimeoutAction, Timer},
            EventLoop, LoopHandle,
        },
        calloop_wayland_source::WaylandSource,
        client::{
            globals::registry_queue_init,
            protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
            Connection, QueueHandle,
        },
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        relative_pointer::{RelativeMotionEvent, RelativePointerHandler, RelativePointerState},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};

use crate::{
    draw::Canvas,
    gui::{AppInterface, Key, KeyInput, Mods, Ui},
    theme::Theme,
};

const BTN_LEFT:  u32 = 0x110;
use smithay_client_toolkit::reexports::protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
const BTN_RIGHT: u32 = 0x111;

struct Shell {
    registry_state: RegistryState,
    seat_state:     SeatState,
    output_state:   OutputState,
    shm:            Shm,
    pool:           SlotPool,
    layer:          LayerSurface,
    handle:         LoopHandle<'static, Shell>,

    ui:         Ui,
    canvas:     Canvas,
    /// Surface size in compositor (logical) pixels.
    surf:       (u32, u32),
    /// Integer output scale (wl_output / preferred buffer scale).
    out_scale:  i32,
    configured: bool,
    exit:       bool,

    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer:  Option<wl_pointer::WlPointer>,
    mods:     Mods,
    /// Output the surface is on (for sizing the drag origin).
    cur_output: Option<wl_output::WlOutput>,
    /// Left button held on empty background: window is being dragged.
    drag:     bool,
    /// Drag motion not yet applied, and whether a frame callback is outstanding.
    pending:  (f64, f64),
    frame_wait: bool,
    rel_state: RelativePointerState,
    rel:      Option<ZwpRelativePointerV1>,
    /// Top-left margin once the window has been moved (None = still centred).
    pos:      Option<(f64, f64)>,
}

pub fn run(app: Box<dyn AppInterface>, theme: Arc<Theme>) -> Result<(), Box<dyn Error>> {
    let conn = Connection::connect_to_env()
        .map_err(|e| format!("cannot connect to a Wayland compositor: {e}"))?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh = event_queue.handle();

    let mut event_loop: EventLoop<Shell> = EventLoop::try_new()?;
    let handle = event_loop.handle();
    WaylandSource::new(conn.clone(), event_queue).insert(handle.clone())?;

    // Tray threads poke this when an item changes so the UI redraws promptly.
    let (ping, ping_source) = make_ping()?;
    crate::sni::set_repaint_hook(move || ping.ping());

    let ui = Ui::new(app, theme);
    let (lw, lh) = ui.size();
    let surf = ((lw * ui.theme_scaling()).round().max(1.0) as u32, (lh * ui.theme_scaling()).round().max(1.0) as u32);

    let compositor  = CompositorState::bind(&globals, &qh).map_err(|_| "wl_compositor missing")?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|_| "this compositor does not support wlr-layer-shell (wlroots-based compositors do)")?;
    let shm         = Shm::bind(&globals, &qh).map_err(|_| "wl_shm missing")?;

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("tusk-launcher"), None);
    layer.set_anchor(Anchor::empty());                       // centred on the output
    layer.set_exclusive_zone(-1);                            // ignore panels/bars: centre on the whole output
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    layer.set_size(surf.0, surf.1);
    layer.commit();                                          // initial commit → compositor sends configure

    let pool = SlotPool::new((surf.0 * surf.1 * 4) as usize, &shm)?;

    let mut shell = Shell {
        registry_state: RegistryState::new(&globals),
        seat_state:     SeatState::new(&globals, &qh),
        output_state:   OutputState::new(&globals, &qh),
        shm, pool, layer, handle: handle.clone(),
        canvas: Canvas::new(1, 1, 1.0),
        ui, surf, out_scale: 1, configured: false, exit: false,
        keyboard: None, pointer: None, mods: Mods::default(),
        cur_output: None, drag: false, pos: None, pending: (0.0, 0.0), frame_wait: false,
        rel_state: RelativePointerState::bind(&globals, &qh), rel: None,
    };

    // Wake-ups from tray threads.
    handle.insert_source(ping_source, |_, _, s: &mut Shell| { s.ui.dirty = true; s.redraw(); })?;
    // Clock, background scan results, marquee animation.
    handle.insert_source(Timer::from_duration(Duration::from_millis(200)), |_, _, s: &mut Shell| {
        let next = s.ui.tick();
        s.redraw();
        TimeoutAction::ToDuration(next)
    })?;

    while !shell.exit && !shell.ui.should_quit() {
        event_loop.dispatch(None, &mut shell)?;
    }
    Ok(())
}

impl Shell {
    /// Draw if the UI says something changed.
    fn redraw(&mut self) {
        if !self.configured || !self.ui.dirty { return; }
        let (lw, lh) = self.ui.size();
        let (pw, ph) = (self.surf.0 as i32 * self.out_scale, self.surf.1 as i32 * self.out_scale);
        if pw <= 0 || ph <= 0 { return; }
        let scale = pw as f32 / lw; // theme px → buffer px
        if self.canvas.w != pw as usize || self.canvas.h != ph as usize || (self.canvas.scale - scale).abs() > f32::EPSILON {
            self.canvas = Canvas::new(pw as usize, ph as usize, scale);
        }
        let _ = lh;
        self.ui.render(&mut self.canvas);

        let Ok((buffer, bytes)) = self.pool.create_buffer(pw, ph, pw * 4, wl_shm::Format::Argb8888) else { return };
        for (dst, src) in bytes.chunks_exact_mut(4).zip(&self.canvas.px) {
            dst.copy_from_slice(&src.to_le_bytes());
        }
        let surface = self.layer.wl_surface();
        surface.set_buffer_scale(self.out_scale);
        surface.damage_buffer(0, 0, pw, ph);
        if buffer.attach_to(surface).is_err() { return; }
        self.layer.commit();
    }

    /// Move the window by `d` logical px. Layer surfaces cannot be dragged by the
    /// compositor, so we switch from "centred" to top-left anchoring + margins.
    fn drag_by(&mut self, qh: &QueueHandle<Self>, d: (f64, f64)) {
        self.pending = (self.pending.0 + d.0, self.pending.1 + d.1);
        if !self.frame_wait { self.flush_drag(qh); }
    }

    /// Apply accumulated drag motion: at most one commit per compositor frame.
    fn flush_drag(&mut self, qh: &QueueHandle<Self>) {
        let d = std::mem::take(&mut self.pending);
        if d == (0.0, 0.0) { return; }
        if self.pos.is_none() {
            let out = self.cur_output.as_ref().and_then(|o| self.output_state.info(o))
                .or_else(|| self.output_state.outputs().next().and_then(|o| self.output_state.info(&o)));
            let Some((ow, oh)) = out.and_then(|i| i.logical_size) else { return };
            self.pos = Some((((ow - self.surf.0 as i32) / 2) as f64, ((oh - self.surf.1 as i32) / 2) as f64));
            self.layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        }
        let (x, y) = self.pos.unwrap();
        let (x, y) = ((x + d.0).max(0.0), (y + d.1).max(0.0));
        self.pos = Some((x, y));
        self.layer.set_margin(y.round() as i32, 0, 0, x.round() as i32);
        self.layer.wl_surface().frame(qh, self.layer.wl_surface().clone());
        self.frame_wait = true;
        self.layer.commit();
    }

    /// Compositor (logical) coordinates → theme pixels.
    fn to_theme(&self, p: (f64, f64)) -> (f32, f32) {
        let k = self.ui.size().0 / self.surf.0 as f32;
        (p.0 as f32 * k, p.1 as f32 * k)
    }

    fn handle_key(&mut self, ev: KeyEvent) {
        let key = match ev.keysym {
            Keysym::Return | Keysym::KP_Enter => Some(Key::Enter),
            Keysym::Escape    => Some(Key::Escape),
            Keysym::BackSpace => Some(Key::Backspace),
            Keysym::Delete | Keysym::KP_Delete => Some(Key::Delete),
            Keysym::Left      => Some(Key::Left),
            Keysym::Right     => Some(Key::Right),
            Keysym::Home      => Some(Key::Home),
            Keysym::End       => Some(Key::End),
            Keysym::Up        => Some(Key::Up),
            Keysym::Down      => Some(Key::Down),
            _ => None,
        };
        if let Some(k) = key {
            self.ui.key(KeyInput::Key(k), self.mods);
        } else if self.mods.ctrl || self.mods.alt {
            if let Some(c) = ev.keysym.key_char() {
                self.ui.key(KeyInput::Text(&c.to_lowercase().to_string()), self.mods);
            }
        } else if let Some(t) = ev.utf8.as_deref().filter(|t| !t.is_empty() && !t.chars().any(char::is_control)) {
            self.ui.key(KeyInput::Text(t), self.mods);
        }
        self.redraw();
    }
}

// ── protocol handlers ────────────────────────────────────────────────────────

impl CompositorHandler for Shell {
    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, factor: i32) {
        self.out_scale = factor.max(1);
        self.ui.dirty = true;
        self.redraw();
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_wait = false;
        if self.drag { self.flush_drag(qh); } else { self.pending = (0.0, 0.0); }
    }
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, o: &wl_output::WlOutput) { self.cur_output = Some(o.clone()); }
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for Shell {
    fn output_state(&mut self) -> &mut OutputState { &mut self.output_state }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Shell {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) { self.exit = true; }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface, cfg: LayerSurfaceConfigure, _: u32) {
        if cfg.new_size.0 > 0 && cfg.new_size.1 > 0 { self.surf = cfg.new_size; }
        self.configured = true;
        self.ui.dirty = true;
        self.redraw();
    }
}

impl SeatHandler for Shell {
    fn seat_state(&mut self) -> &mut SeatState { &mut self.seat_state }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            let handle = self.handle.clone();
            self.keyboard = self.seat_state
                .get_keyboard_with_repeat(qh, &seat, None, handle, Box::new(|s: &mut Shell, _, ev| s.handle_key(ev)))
                .ok();
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
            self.rel = self.pointer.as_ref().and_then(|p| self.rel_state.get_relative_pointer(p, qh).ok());
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard { if let Some(k) = self.keyboard.take() { k.release(); } }
        if cap == Capability::Pointer  { if let Some(p) = self.pointer.take()  { p.release(); }
                                              if let Some(r) = self.rel.take() { r.destroy(); } }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for Shell {
    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {}
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {}

    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, ev: KeyEvent) {
        self.handle_key(ev);
    }
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}

    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, m: Modifiers, _: u32) {
        self.mods = Mods { ctrl: m.ctrl, alt: m.alt };
    }
}

impl PointerHandler for Shell {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for ev in events {
            if &ev.surface != self.layer.wl_surface() { continue; }
            let (x, y) = self.to_theme(ev.position);
            match ev.kind {
                PointerEventKind::Enter { .. } => self.ui.pointer_motion(x, y),
                PointerEventKind::Motion { .. } => {
                    if !self.drag { self.ui.pointer_motion(x, y); }
                }
                PointerEventKind::Release { button, .. } if button == BTN_LEFT => self.drag = false,
                PointerEventKind::Leave { .. } => { self.drag = false; self.ui.pointer_leave() }
                PointerEventKind::Press { button, .. } if button == BTN_LEFT || button == BTN_RIGHT => {
                    if button == BTN_LEFT && self.ui.is_background(x, y) { self.drag = true; }
                    self.ui.pointer_button(x, y, button == BTN_RIGHT);
                }
                PointerEventKind::Axis { horizontal, vertical, .. } => {
                    self.ui.scroll(horizontal.absolute as f32, vertical.absolute as f32, (horizontal.discrete, vertical.discrete));
                }
                _ => {}
            }
        }
        self.redraw();
    }
}

impl ShmHandler for Shell {
    fn shm_state(&mut self) -> &mut Shm { &mut self.shm }
}

delegate_compositor!(Shell);
delegate_output!(Shell);
delegate_shm!(Shell);
delegate_seat!(Shell);
delegate_keyboard!(Shell);
delegate_pointer!(Shell);
delegate_relative_pointer!(Shell);

impl RelativePointerHandler for Shell {
    fn relative_pointer_motion(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &ZwpRelativePointerV1, _: &wl_pointer::WlPointer, ev: RelativeMotionEvent) {
        if self.drag { self.drag_by(qh, ev.delta); }
    }
}
delegate_layer!(Shell);
delegate_registry!(Shell);

impl ProvidesRegistryState for Shell {
    fn registry(&mut self) -> &mut RegistryState { &mut self.registry_state }
    registry_handlers![OutputState, SeatState];
}
