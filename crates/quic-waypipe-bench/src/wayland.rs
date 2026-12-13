use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::{debug, info, warn};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::{self, KeyState, WlKeyboard};
use wayland_client::protocol::wl_pointer::{self, ButtonState, WlPointer};
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, Capability, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_feedback_v1::{
    self, ZwpLinuxDmabufFeedbackV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::{
    self, ZwpLinuxDmabufV1,
};
use wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::{
    self, Mode as DecorationMode, ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

use crate::buffer::{DirtyHistory, Swapchain};
use crate::cli::{BenchCli, BufferMode, LoadPattern, PacingMode, ResolutionPreset};
use crate::gbm::{resolve_render_node, GbmDevice, GbmLib};
use crate::hud::{
    hit_test_buttons, is_header_drag_area, layout_buttons, render_hud, HudAction, HudSnapshot,
};
use crate::metrics::{FrameSample, GraphHistory, GraphPoint, RollingStats, GRAPH_BUCKET_MS};
use crate::patterns::{PatternRenderer, Rect};

#[derive(Debug, Clone, Copy)]
struct FormatTableEntry {
    format: u32,
    modifier: u64,
}

#[derive(Debug, Default)]
struct DmabufFeedbackState {
    table: Vec<FormatTableEntry>,
    main_device: Option<u64>,
    supported: HashMap<u32, Vec<u64>>,
    done: bool,
}

pub struct WaylandState {
    compositor: Option<WlCompositor>,
    compositor_version: u32,
    shm: Option<WlShm>,
    wm_base: Option<XdgWmBase>,
    decoration_mgr: Option<ZxdgDecorationManagerV1>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    dmabuf_version: u32,
    dmabuf_feedback: Option<ZwpLinuxDmabufFeedbackV1>,
    seat: Option<WlSeat>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,

    surface: Option<WlSurface>,
    xdg_surface: Option<XdgSurface>,
    xdg_toplevel: Option<XdgToplevel>,
    toplevel_decoration: Option<ZxdgToplevelDecorationV1>,

    configured: bool,
    closed: bool,
    pending_configure_size: Option<(u32, u32)>,
    pending_manual_resize: Option<(u32, u32)>,

    feedback_state: DmabufFeedbackState,
    legacy_modifiers: HashMap<u32, Vec<u64>>,

    pub pending_dmabuf_create: Option<std::result::Result<Option<WlBuffer>, String>>,
    released_buffers: Vec<ObjectId>,

    frame_cb_in_flight: Option<Instant>,
    last_frame_cb_ms: Option<f64>,

    pointer_x: f64,
    pointer_y: f64,
    pending_actions: Vec<UiEvent>,
}

enum UiEvent {
    Hud(HudAction),
    SetFps(u32),
    Reset,
    Quit,
    Echo { label: String, at: Instant },
    StartMove { serial: u32 },
}

impl WaylandState {
    fn new() -> Self {
        Self {
            compositor: None,
            compositor_version: 0,
            shm: None,
            wm_base: None,
            decoration_mgr: None,
            dmabuf: None,
            dmabuf_version: 0,
            dmabuf_feedback: None,
            seat: None,
            keyboard: None,
            pointer: None,
            surface: None,
            xdg_surface: None,
            xdg_toplevel: None,
            toplevel_decoration: None,
            configured: false,
            closed: false,
            pending_configure_size: None,
            pending_manual_resize: None,
            feedback_state: DmabufFeedbackState::default(),
            legacy_modifiers: HashMap::new(),
            pending_dmabuf_create: None,
            released_buffers: Vec::new(),
            frame_cb_in_flight: None,
            last_frame_cb_ms: None,
            pointer_x: 0.0,
            pointer_y: 0.0,
            pending_actions: Vec::new(),
        }
    }

    fn allowed_modifiers_for(&self, fourcc: u32) -> Vec<u64> {
        if let Some(mods) = self.feedback_state.supported.get(&fourcc) {
            if !mods.is_empty() {
                return mods.clone();
            }
        }
        if let Some(mods) = self.legacy_modifiers.get(&fourcc) {
            if !mods.is_empty() {
                return mods.clone();
            }
        }
        Vec::new()
    }

    fn dmabuf_supports_fourcc(&self, fourcc: u32) -> bool {
        if self.dmabuf.is_none() {
            return false;
        }
        if self.dmabuf_version >= 4 && self.feedback_state.done {
            return self
                .feedback_state
                .supported
                .get(&fourcc)
                .is_some_and(|v| !v.is_empty());
        }
        if !self.legacy_modifiers.is_empty() {
            return self.legacy_modifiers.contains_key(&fourcc);
        }
        true
    }
}

impl Dispatch<WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    let v = version.min(6);
                    state.compositor = Some(registry.bind::<WlCompositor, _, _>(name, v, qh, ()));
                    state.compositor_version = v;
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<WlShm, _, _>(name, version.min(2), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base =
                        Some(registry.bind::<XdgWmBase, _, _>(name, version.min(6), qh, ()));
                }
                "zxdg_decoration_manager_v1" => {
                    state.decoration_mgr = Some(
                        registry.bind::<ZxdgDecorationManagerV1, _, _>(name, version.min(1), qh, ()),
                    );
                }
                "zwp_linux_dmabuf_v1" => {
                    let v = version.min(4);
                    state.dmabuf =
                        Some(registry.bind::<ZwpLinuxDmabufV1, _, _>(name, v, qh, ()));
                    state.dmabuf_version = v;
                }
                "wl_seat" => {
                    state.seat = Some(registry.bind::<WlSeat, _, _>(name, version.min(7), qh, ()));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<WlCompositor, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlCompositor,
        _: <WlCompositor as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlRegion, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlRegion,
        _: <WlRegion as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSurface, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShm, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShmPool, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &WlShmPool,
        _: <WlShmPool as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlBuffer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.released_buffers.push(buffer.id());
        }
    }
}

impl Dispatch<WlCallback, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            if let Some(sent_at) = state.frame_cb_in_flight.take() {
                state.last_frame_cb_ms = Some(sent_at.elapsed().as_secs_f64() * 1000.0);
            }
        }
    }
}

impl Dispatch<XdgWmBase, ()> for WaylandState {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for WaylandState {
    fn event(
        state: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<XdgToplevel, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                state.pending_configure_size = Some((width as u32, height as u32));
            }
            xdg_toplevel::Event::Close => {
                state.closed = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgDecorationManagerV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &ZxdgDecorationManagerV1,
        _: <ZxdgDecorationManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, ()> for WaylandState {
    fn event(
        _: &mut Self,
        _: &ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            debug!(?mode, "xdg-decoration configured");
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_v1::Event::Format { format } => {
                state.legacy_modifiers.entry(format).or_default();
            }
            zwp_linux_dmabuf_v1::Event::Modifier {
                format,
                modifier_hi,
                modifier_lo,
            } => {
                let modifier = ((modifier_hi as u64) << 32) | (modifier_lo as u64);
                let list = state.legacy_modifiers.entry(format).or_default();
                if !list.contains(&modifier) {
                    list.push(modifier);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => {
                let byte_len = size as usize;
                if byte_len >= 16 {
                    let mapped = unsafe {
                        libc::mmap(
                            ptr::null_mut(),
                            byte_len,
                            libc::PROT_READ,
                            libc::MAP_PRIVATE,
                            fd.as_raw_fd(),
                            0,
                        )
                    };
                    if mapped != libc::MAP_FAILED {
                        let count = byte_len / 16;
                        let mut table = Vec::with_capacity(count);
                        for idx in 0..count {
                            unsafe {
                                let entry_ptr = (mapped as *const u8).add(idx * 16);
                                let format = ptr::read_unaligned(entry_ptr as *const u32);
                                let modifier = ptr::read_unaligned(entry_ptr.add(8) as *const u64);
                                table.push(FormatTableEntry { format, modifier });
                            }
                        }
                        unsafe {
                            libc::munmap(mapped, byte_len);
                        }
                        state.feedback_state.table = table;
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } => {
                state.feedback_state.main_device = decode_dev_t(&device);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                for chunk in indices.chunks_exact(2) {
                    let idx = u16::from_ne_bytes([chunk[0], chunk[1]]) as usize;
                    if let Some(entry) = state.feedback_state.table.get(idx) {
                        let mods = state
                            .feedback_state
                            .supported
                            .entry(entry.format)
                            .or_default();
                        if !mods.contains(&entry.modifier) {
                            mods.push(entry.modifier);
                        }
                    }
                }
            }
            zwp_linux_dmabuf_feedback_v1::Event::Done => {
                state.feedback_state.done = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, (u64, usize)> for WaylandState {
    fn event(
        state: &mut Self,
        params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        tag: &(u64, usize),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                state.pending_dmabuf_create = Some(Ok(Some(buffer)));
                params.destroy();
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                state.pending_dmabuf_create =
                    Some(Err(format!("zwp_linux_buffer_params_v1 failed for slot {}", tag.1)));
                params.destroy();
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandState, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

impl Dispatch<WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
            if caps.contains(Capability::Pointer) && state.pointer.is_none() {
                state.pointer = Some(seat.get_pointer(qh, ()));
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { fd, .. } => {
                // Drop OwnedFd immediately; we match raw Linux evdev keycodes directly.
                drop(fd);
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(KeyState::Pressed),
                ..
            } => {
                let now = Instant::now();
                match key {
                    1 => state.pending_actions.push(UiEvent::Quit), // KEY_ESC
                    2 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::SetMode(BufferMode::DmabufXr24))), // KEY_1
                    3 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::SetMode(BufferMode::DmabufAr24))), // KEY_2
                    4 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::SetMode(BufferMode::Shm))), // KEY_3
                    11 => state.pending_actions.push(UiEvent::Reset), // KEY_0
                    12 | 74 => state.pending_actions.push(UiEvent::SetFps(u32::MAX)), // KEY_MINUS / KPMINUS -> sentinel handled below
                    13 | 78 => state.pending_actions.push(UiEvent::SetFps(u32::MAX - 1)), // KEY_EQUAL / KPPLUS
                    16 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::SetPattern(LoadPattern::Plasma))), // KEY_Q
                    17 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::SetPattern(LoadPattern::Entropy))), // KEY_W
                    18 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::SetPattern(LoadPattern::Partial))), // KEY_E
                    19 => state.pending_actions.push(UiEvent::SetFps(0)), // KEY_R -> cycle resolution sentinel
                    25 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::TogglePause)), // KEY_P
                    34 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::ToggleGraph)), // KEY_G
                    47 => state
                        .pending_actions
                        .push(UiEvent::Hud(HudAction::TogglePacing)), // KEY_V
                    59 => state.pending_actions.push(UiEvent::Hud(
                        HudAction::SetResolution(ResolutionPreset::Svga800x600),
                    )), // KEY_F1
                    60 => state.pending_actions.push(UiEvent::Hud(
                        HudAction::SetResolution(ResolutionPreset::Hd1280x720),
                    )), // KEY_F2
                    61 => state.pending_actions.push(UiEvent::Hud(
                        HudAction::SetResolution(ResolutionPreset::Fhd1920x1080),
                    )), // KEY_F3
                    other => state.pending_actions.push(UiEvent::Echo {
                        label: evdev_key_label(other),
                        at: now,
                    }),
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;
            }
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            } => {
                state.pointer_x = surface_x;
                state.pointer_y = surface_y;
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(ButtonState::Pressed),
                ..
            } => {
                if button == 0x110 {
                    // BTN_LEFT: handled in main loop where current layout/buttons are known.
                    state.pending_actions.push(UiEvent::StartMove { serial });
                } else {
                    state.pending_actions.push(UiEvent::Echo {
                        label: format!("BTN_{button:#x}"),
                        at: Instant::now(),
                    });
                }
            }
            _ => {}
        }
    }
}

fn emit_bench_error(msg: &str) {
    let clean: String = msg.split_whitespace().collect::<Vec<_>>().join(" ");
    if !clean.is_empty() {
        eprintln!("QWP_BENCH_ERROR: {clean}");
    }
}

fn emit_bench_warn(msg: &str) {
    let clean: String = msg.split_whitespace().collect::<Vec<_>>().join(" ");
    if !clean.is_empty() {
        eprintln!("QWP_BENCH_WARN: {clean}");
    }
}

fn decode_dev_t(bytes: &[u8]) -> Option<u64> {
    if bytes.len() >= 8 {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(&bytes[..8]);
        Some(u64::from_ne_bytes(arr))
    } else if bytes.len() >= 4 {
        let mut arr = [0u8; 4];
        arr.copy_from_slice(&bytes[..4]);
        Some(u32::from_ne_bytes(arr) as u64)
    } else {
        None
    }
}

fn evdev_key_label(code: u32) -> String {
    match code {
        57 => "SPACE".to_string(),
        28 => "ENTER".to_string(),
        15 => "TAB".to_string(),
        14 => "BACKSPACE".to_string(),
        30 => "KEY_A".to_string(),
        48 => "KEY_B".to_string(),
        46 => "KEY_C".to_string(),
        32 => "KEY_D".to_string(),
        33 => "KEY_F".to_string(),
        34 => "KEY_G".to_string(),
        35 => "KEY_H".to_string(),
        103 => "UP".to_string(),
        108 => "DOWN".to_string(),
        105 => "LEFT".to_string(),
        106 => "RIGHT".to_string(),
        _ => format!("KEY_{code}"),
    }
}

struct ActiveRuntime {
    mode: BufferMode,
    pattern: LoadPattern,
    width: u32,
    height: u32,
    pacing: PacingMode,
    fps: u32,
    paused: bool,
    show_controls: bool,
    show_graph: bool,
    frame_seq: u64,
    generation: u64,
    start_instant: Instant,
    shadow_buf: Vec<u32>,
    pattern_renderer: PatternRenderer,
    dirty_history: DirtyHistory,
    swapchain: Option<Swapchain>,
    gbm_device: Option<GbmDevice>,
    gbm_lib: Option<Arc<GbmLib>>,
    drm_node_label: String,
    status_warning: Option<String>,
    stats: RollingStats,
    graph_history: GraphHistory,
    graph_buf: Vec<GraphPoint>,
    next_graph_tick: Instant,
    last_emitted_diag: Option<String>,
    stall_warned_for_mode: bool,
    echo_count: u64,
    echo_polarity: bool,
    echo_last_label: String,
    echo_last_at: Option<Instant>,
    echo_pending_commit_since: Option<Instant>,
    echo_commit_latency_ms: Option<f64>,
    wait_rel_start: Option<Instant>,
    last_wait_rel_ms: f64,
    last_draw_ms: f64,
    last_upload_ms: f64,
    last_commit_ms: f64,
    force_full_redraw: bool,
    toolbar_dirty: bool,
}

impl ActiveRuntime {
    #[allow(clippy::too_many_arguments)]
    fn rebuild_swapchain(
        &mut self,
        requested: BufferMode,
        width: u32,
        height: u32,
        strict_mode: bool,
        cli_drm_node: Option<&std::path::Path>,
        state: &mut WaylandState,
        event_queue: &mut EventQueue<WaylandState>,
        conn: &Connection,
    ) -> Result<()> {
        if let Some(old) = self.swapchain.take() {
            old.destroy(conn);
        }

        self.width = width;
        self.height = height;
        self.shadow_buf.resize((width as usize) * (height as usize), 0xFF10_141C);
        self.pattern_renderer.reset_background();
        self.dirty_history.clear();
        self.force_full_redraw = true;
        self.toolbar_dirty = true;
        self.generation += 1;
        self.stall_warned_for_mode = false;

        let qh = event_queue.handle();

        if requested.is_dmabuf() {
            match self.try_build_dmabuf(requested, width, height, cli_drm_node, state, event_queue)
            {
                Ok(sc) => {
                    self.mode = requested;
                    self.status_warning = None;
                    self.last_emitted_diag = None;
                    self.swapchain = Some(sc);
                    apply_opaque_region(state, &qh, requested, width, height);
                    return Ok(());
                }
                Err(err) => {
                    if strict_mode {
                        emit_bench_error(&format!(
                            "DMABUF ({}) initialization failed in strict mode: {err}",
                            requested.label()
                        ));
                        return Err(err);
                    }
                    warn!(mode = ?requested, error = %err, "DMABUF init failed; falling back to wl_shm");
                    let diag_msg = if state.dmabuf.is_none() {
                        format!(
                            "DMABUF ({}) requested, but compositor does not expose zwp_linux_dmabuf_v1 (check --no-gpu or GPU/Vulkan settings); falling back to WL_SHM",
                            requested.label()
                        )
                    } else {
                        format!(
                            "DMABUF ({}) init failed ({err}); falling back to WL_SHM",
                            requested.label()
                        )
                    };
                    if self.last_emitted_diag.as_deref() != Some(diag_msg.as_str()) {
                        emit_bench_error(&diag_msg);
                        self.last_emitted_diag = Some(diag_msg);
                    }
                    self.status_warning = Some(format!("{} -> SHM ({err})", requested.label()));
                }
            }
        } else {
            self.status_warning = None;
            self.last_emitted_diag = None;
        }

        let shm = state
            .shm
            .as_ref()
            .context("compositor does not expose wl_shm")?;
        let sc = Swapchain::create_shm(shm, &qh, width, height, self.generation)?;
        self.mode = BufferMode::Shm;
        self.swapchain = Some(sc);
        apply_opaque_region(state, &qh, BufferMode::Shm, width, height);
        Ok(())
    }

    fn try_build_dmabuf(
        &mut self,
        mode: BufferMode,
        width: u32,
        height: u32,
        cli_drm_node: Option<&std::path::Path>,
        state: &mut WaylandState,
        event_queue: &mut EventQueue<WaylandState>,
    ) -> Result<Swapchain> {
        let dmabuf = state
            .dmabuf
            .clone()
            .context("compositor does not expose zwp_linux_dmabuf_v1 (waypipe --no-gpu?)")?;
        let fourcc = mode.drm_fourcc().context("missing DRM fourcc")?;
        if !state.dmabuf_supports_fourcc(fourcc) {
            bail!("compositor dmabuf feedback does not advertise {}", mode.label());
        }

        if self.gbm_device.is_none() {
            let lib = match &self.gbm_lib {
                Some(l) => Arc::clone(l),
                None => {
                    let loaded = GbmLib::load()?;
                    self.gbm_lib = Some(Arc::clone(&loaded));
                    loaded
                }
            };
            let node_path = resolve_render_node(cli_drm_node, state.feedback_state.main_device)?;
            let dev = GbmDevice::open(lib, node_path)?;
            self.drm_node_label = dev
                .node_path()
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("renderD?")
                .to_string();
            info!(
                drm_node = %dev.node_path().display(),
                backend = dev.backend_name(),
                "opened GBM device for DMABUF allocation"
            );
            self.gbm_device = Some(dev);
        }

        let gbm = self.gbm_device.as_ref().expect("gbm device initialized");
        let allowed_mods = state.allowed_modifiers_for(fourcc);
        Swapchain::create_dmabuf(
            mode,
            &dmabuf,
            gbm,
            &allowed_mods,
            width,
            height,
            self.generation,
            state,
            event_queue,
        )
    }
}

fn apply_opaque_region(
    state: &WaylandState,
    qh: &QueueHandle<WaylandState>,
    mode: BufferMode,
    width: u32,
    height: u32,
) {
    let Some(surface) = state.surface.as_ref() else {
        return;
    };
    let Some(compositor) = state.compositor.as_ref() else {
        return;
    };

    if matches!(mode, BufferMode::DmabufAr24) {
        surface.set_opaque_region(None);
    } else {
        let region = compositor.create_region(qh, ());
        region.add(0, 0, width as i32, height as i32);
        surface.set_opaque_region(Some(&region));
        region.destroy();
    }
}

fn emit_report(report: &crate::metrics::StatsReport, json_stats: bool) {
    if json_stats {
        if let Ok(line) = serde_json::to_string(report) {
            println!("{line}");
        }
    } else {
        println!("{}", report.format_human());
    }
}

/// Run the Wayland benchmark GUI session until window close, `Esc`, or `--duration` expiry.
pub fn run(cli: BenchCli) -> Result<()> {
    let conn = Connection::connect_to_env()
        .context("failed to connect to Wayland display (is WAYLAND_DISPLAY set?)")?;
    let display = conn.display();
    let mut event_queue: EventQueue<WaylandState> = conn.new_event_queue();
    let qh = event_queue.handle();

    let mut state = WaylandState::new();
    let _registry = display.get_registry(&qh, ());

    // First roundtrip discovers globals; second roundtrip collects dmabuf feedback / legacy formats.
    event_queue.roundtrip(&mut state)?;
    if let Some(dmabuf) = state.dmabuf.as_ref() {
        if state.dmabuf_version >= 4 {
            state.dmabuf_feedback = Some(dmabuf.get_default_feedback(&qh, ()));
        }
    }
    event_queue.roundtrip(&mut state)?;

    let compositor = state
        .compositor
        .clone()
        .context("Wayland compositor missing wl_compositor")?;
    let wm_base = state
        .wm_base
        .clone()
        .context("Wayland compositor missing xdg_wm_base")?;

    let surface = compositor.create_surface(&qh, ());
    let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
    let xdg_toplevel = xdg_surface.get_toplevel(&qh, ());
    xdg_toplevel.set_title("quic-waypipe-bench".to_string());
    xdg_toplevel.set_app_id("quic-waypipe-bench".to_string());

    if let Some(dec_mgr) = state.decoration_mgr.as_ref() {
        let dec = dec_mgr.get_toplevel_decoration(&xdg_toplevel, &qh, ());
        dec.set_mode(DecorationMode::ServerSide);
        state.toplevel_decoration = Some(dec);
    }

    state.surface = Some(surface);
    state.xdg_surface = Some(xdg_surface);
    state.xdg_toplevel = Some(xdg_toplevel);

    // Initial empty commit to receive xdg_surface.configure.
    state.surface.as_ref().unwrap().commit();
    while !state.configured && !state.closed {
        event_queue.blocking_dispatch(&mut state)?;
    }
    if state.closed {
        return Ok(());
    }

    let (init_w, init_h) = cli.initial_dimensions();
    let mut runtime = ActiveRuntime {
        mode: cli.mode,
        pattern: cli.pattern,
        width: init_w,
        height: init_h,
        pacing: cli.pacing,
        fps: cli.fps,
        paused: false,
        show_controls: !cli.no_hud_controls,
        show_graph: !cli.no_graph,
        frame_seq: 0,
        generation: 0,
        start_instant: Instant::now(),
        shadow_buf: Vec::new(),
        pattern_renderer: PatternRenderer::new(),
        dirty_history: DirtyHistory::new(),
        swapchain: None,
        gbm_device: None,
        gbm_lib: None,
        drm_node_label: "cpu".to_string(),
        status_warning: None,
        stats: RollingStats::new(),
        graph_history: GraphHistory::new(),
        graph_buf: Vec::with_capacity(crate::metrics::GRAPH_HISTORY_LEN),
        next_graph_tick: Instant::now() + Duration::from_millis(GRAPH_BUCKET_MS),
        last_emitted_diag: None,
        stall_warned_for_mode: false,
        echo_count: 0,
        echo_polarity: false,
        echo_last_label: "NONE".to_string(),
        echo_last_at: None,
        echo_pending_commit_since: None,
        echo_commit_latency_ms: None,
        wait_rel_start: None,
        last_wait_rel_ms: 0.0,
        last_draw_ms: 0.0,
        last_upload_ms: 0.0,
        last_commit_ms: 0.0,
        force_full_redraw: true,
        toolbar_dirty: true,
    };

    // Ignore initial compositor-proposed size if CLI explicitly specified dimensions.
    state.pending_configure_size = None;
    state.pending_manual_resize = Some((init_w, init_h));

    runtime.rebuild_swapchain(
        cli.mode,
        init_w,
        init_h,
        cli.strict_mode,
        cli.drm_node.as_deref(),
        &mut state,
        &mut event_queue,
        &conn,
    )?;

    let mut next_frame_at = Instant::now();
    let stats_interval = if cli.stats_interval > 0 {
        Some(Duration::from_secs(cli.stats_interval))
    } else {
        None
    };
    let mut next_stats_at = stats_interval.map(|d| Instant::now() + d);
    let end_at = cli.duration.map(|s| Instant::now() + Duration::from_secs(s));

    while !state.closed {
        event_queue.dispatch_pending(&mut state)?;
        if state.closed {
            break;
        }

        // Release notifications from compositor
        for id in state.released_buffers.drain(..) {
            if let Some(sc) = runtime.swapchain.as_mut() {
                sc.mark_released(&id);
            }
        }

        // Handle compositor resize events
        if let Some((cfg_w, cfg_h)) = state.pending_configure_size.take() {
            if let Some((req_w, req_h)) = state.pending_manual_resize {
                if cfg_w == req_w && cfg_h == req_h {
                    state.pending_manual_resize = None;
                }
            } else if (cfg_w, cfg_h) != (runtime.width, runtime.height)
                && cfg_w >= 320
                && cfg_h >= 240
            {
                runtime.rebuild_swapchain(
                    runtime.mode,
                    cfg_w,
                    cfg_h,
                    false,
                    cli.drm_node.as_deref(),
                    &mut state,
                    &mut event_queue,
                    &conn,
                )?;
            }
        }

        // Process keyboard & pointer UI events
        let actions: Vec<UiEvent> = state.pending_actions.drain(..).collect();
        for ev in actions {
            match ev {
                UiEvent::Quit => {
                    state.closed = true;
                    break;
                }
                UiEvent::Reset => {
                    runtime.frame_seq = 0;
                    runtime.start_instant = Instant::now();
                    runtime.echo_count = 0;
                    runtime.echo_polarity = false;
                    runtime.echo_last_label = "NONE".to_string();
                    runtime.echo_last_at = None;
                    runtime.echo_commit_latency_ms = None;
                    runtime.stats.reset();
                    runtime.graph_history.reset();
                    runtime.next_graph_tick = Instant::now() + Duration::from_millis(GRAPH_BUCKET_MS);
                    runtime.stall_warned_for_mode = false;
                    runtime.force_full_redraw = true;
                }
                UiEvent::SetFps(0) => {
                    // Sentinel for KEY_R: cycle resolution preset
                    let cur = ResolutionPreset::from_dimensions(runtime.width, runtime.height)
                        .unwrap_or(ResolutionPreset::Hd1280x720);
                    let next = cur.next();
                    let (nw, nh) = next.dimensions();
                    state.pending_manual_resize = Some((nw, nh));
                    runtime.rebuild_swapchain(
                        runtime.mode,
                        nw,
                        nh,
                        false,
                        cli.drm_node.as_deref(),
                        &mut state,
                        &mut event_queue,
                        &conn,
                    )?;
                }
                UiEvent::SetFps(code) if code == u32::MAX => {
                    runtime.fps = runtime.fps.saturating_sub(10).max(10);
                }
                UiEvent::SetFps(code) if code == u32::MAX - 1 => {
                    runtime.fps = (runtime.fps + 10).min(240);
                }
                UiEvent::SetFps(f) => {
                    runtime.fps = f.clamp(1, 240);
                }
                UiEvent::Echo { label, at } => {
                    runtime.echo_count += 1;
                    runtime.echo_polarity = !runtime.echo_polarity;
                    runtime.echo_last_label = label;
                    runtime.echo_last_at = Some(at);
                    runtime.echo_pending_commit_since = Some(at);
                }
                UiEvent::StartMove { serial } => {
                    let buttons = layout_buttons(
                        runtime.width,
                        runtime.show_controls,
                        runtime.mode,
                        runtime.pattern,
                        runtime.pacing,
                        runtime.paused,
                        runtime.show_graph,
                        (runtime.width, runtime.height),
                    );
                    if let Some(hud_action) =
                        hit_test_buttons(state.pointer_x, state.pointer_y, &buttons)
                    {
                        apply_hud_action(
                            hud_action,
                            &mut runtime,
                            &cli,
                            &mut state,
                            &mut event_queue,
                            &conn,
                        )?;
                    } else if is_header_drag_area(
                        state.pointer_x,
                        state.pointer_y,
                        runtime.width,
                        runtime.show_controls,
                        &buttons,
                    ) {
                        if let (Some(toplevel), Some(seat)) =
                            (state.xdg_toplevel.as_ref(), state.seat.as_ref())
                        {
                            toplevel._move(seat, serial);
                        }
                    } else {
                        let now = Instant::now();
                        runtime.echo_count += 1;
                        runtime.echo_polarity = !runtime.echo_polarity;
                        runtime.echo_last_label = "MOUSE_L".to_string();
                        runtime.echo_last_at = Some(now);
                        runtime.echo_pending_commit_since = Some(now);
                    }
                }
                UiEvent::Hud(action) => {
                    apply_hud_action(
                        action,
                        &mut runtime,
                        &cli,
                        &mut state,
                        &mut event_queue,
                        &conn,
                    )?;
                }
            }
        }
        if state.closed {
            break;
        }

        let now = Instant::now();
        if end_at.is_some_and(|end| now >= end) {
            break;
        }

        // Periodic stats logging
        if let (Some(interval), Some(next_at)) = (stats_interval, next_stats_at) {
            if now >= next_at {
                let elapsed_ms = runtime.start_instant.elapsed().as_millis() as u64;
                let mod_hex = runtime
                    .swapchain
                    .as_ref()
                    .map_or_else(|| "none".to_string(), |s| s.modifier_hex());
                let report = runtime.stats.flush_window(
                    interval.as_secs_f64(),
                    elapsed_ms,
                    runtime.mode,
                    runtime.pattern,
                    runtime.width,
                    runtime.height,
                    runtime.pacing,
                    mod_hex,
                    runtime.echo_count,
                );
                emit_report(&report, cli.json_stats);
                next_stats_at = Some(now + interval);
            }
        }

        // 100ms rolling graph sampling & stall detection
        let graph_step = Duration::from_millis(GRAPH_BUCKET_MS);
        if now >= runtime.next_graph_tick {
            let active_wait_ms = runtime
                .wait_rel_start
                .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
            if !runtime.paused {
                let mut ticks = 0u32;
                while now >= runtime.next_graph_tick && ticks < 10 {
                    runtime
                        .graph_history
                        .flush_bucket(graph_step.as_secs_f64(), active_wait_ms);
                    runtime.next_graph_tick += graph_step;
                    ticks += 1;
                }
                if now >= runtime.next_graph_tick {
                    runtime.next_graph_tick = now + graph_step;
                }
                if active_wait_ms >= 3000.0 && !runtime.stall_warned_for_mode {
                    emit_bench_warn(&format!(
                        "persistent buffer release stall ({active_wait_ms:.0}ms in {}); transport, encoder, or decoder may be saturated",
                        runtime.mode.label()
                    ));
                    runtime.stall_warned_for_mode = true;
                }
            } else {
                runtime.next_graph_tick = now + graph_step;
            }
        }

        let frame_interval = Duration::from_secs_f64(1.0 / (runtime.fps.max(1) as f64));
        let ready_by_pacing = match runtime.pacing {
            PacingMode::Fixed => now >= next_frame_at,
            PacingMode::FrameCallback => state.frame_cb_in_flight.is_none(),
        };

        let should_render = (!runtime.paused && ready_by_pacing) || runtime.force_full_redraw;
        if should_render {
            let free_slot = runtime
                .swapchain
                .as_ref()
                .and_then(|sc| sc.acquire_free_slot());

            if let Some(slot_idx) = free_slot {
                if let Some(wait_start) = runtime.wait_rel_start.take() {
                    runtime.last_wait_rel_ms = wait_start.elapsed().as_secs_f64() * 1000.0;
                } else {
                    runtime.last_wait_rel_ms = 0.0;
                }

                render_and_commit_frame(&mut runtime, &mut state, &qh, slot_idx)?;
                if runtime.pacing == PacingMode::Fixed {
                    next_frame_at = if now.saturating_duration_since(next_frame_at) > frame_interval * 4
                    {
                        now + frame_interval
                    } else {
                        next_frame_at + frame_interval
                    };
                }
            } else {
                if runtime.wait_rel_start.is_none() {
                    runtime.wait_rel_start = Some(now);
                    runtime.stats.record_stall();
                }
                if runtime.pacing == PacingMode::Fixed && now >= next_frame_at {
                    next_frame_at = now + frame_interval;
                }
            }
        }

        conn.flush()?;

        // Compute poll timeout until the earliest pending deadline.
        let mut wake_at = end_at;
        if let Some(ns) = next_stats_at {
            wake_at = Some(wake_at.map_or(ns, |w| w.min(ns)));
        }
        if !runtime.paused && runtime.pacing == PacingMode::Fixed {
            wake_at = Some(wake_at.map_or(next_frame_at, |w| w.min(next_frame_at)));
        }
        if !runtime.paused && runtime.show_graph {
            wake_at = Some(wake_at.map_or(runtime.next_graph_tick, |w| w.min(runtime.next_graph_tick)));
        }
        let timeout_ms = match wake_at {
            Some(target) => {
                let dur = target.saturating_duration_since(Instant::now());
                (dur.as_millis() as i32).clamp(1, 1000)
            }
            None => 100,
        };

        if let Some(guard) = event_queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
                    Err(err) => return Err(err).context("Wayland socket read failed"),
                }
            } else {
                drop(guard);
            }
        }
    }

    let elapsed_ms = runtime.start_instant.elapsed().as_millis() as u64;
    let mod_hex = runtime
        .swapchain
        .as_ref()
        .map_or_else(|| "none".to_string(), |s| s.modifier_hex());
    let summary = runtime.stats.summary(
        elapsed_ms,
        runtime.mode,
        runtime.pattern,
        runtime.width,
        runtime.height,
        runtime.pacing,
        mod_hex,
        runtime.echo_count,
    );
    emit_report(&summary, cli.json_stats);

    if let Some(sc) = runtime.swapchain.take() {
        sc.destroy(&conn);
    }
    Ok(())
}

fn apply_hud_action(
    action: HudAction,
    runtime: &mut ActiveRuntime,
    cli: &BenchCli,
    state: &mut WaylandState,
    event_queue: &mut EventQueue<WaylandState>,
    conn: &Connection,
) -> Result<()> {
    match action {
        HudAction::SetMode(mode) => {
            if mode != runtime.mode {
                runtime.rebuild_swapchain(
                    mode,
                    runtime.width,
                    runtime.height,
                    false,
                    cli.drm_node.as_deref(),
                    state,
                    event_queue,
                    conn,
                )?;
            }
        }
        HudAction::SetPattern(pattern) => {
            if pattern != runtime.pattern {
                runtime.pattern = pattern;
                runtime.pattern_renderer.reset_background();
                runtime.force_full_redraw = true;
            }
        }
        HudAction::SetResolution(preset) => {
            let (nw, nh) = preset.dimensions();
            if (nw, nh) != (runtime.width, runtime.height) {
                state.pending_manual_resize = Some((nw, nh));
                runtime.rebuild_swapchain(
                    runtime.mode,
                    nw,
                    nh,
                    false,
                    cli.drm_node.as_deref(),
                    state,
                    event_queue,
                    conn,
                )?;
            }
        }
        HudAction::TogglePacing => {
            runtime.pacing = runtime.pacing.toggle();
            runtime.toolbar_dirty = true;
        }
        HudAction::TogglePause => {
            runtime.paused = !runtime.paused;
            runtime.force_full_redraw = true;
            runtime.toolbar_dirty = true;
        }
        HudAction::ToggleGraph => {
            runtime.show_graph = !runtime.show_graph;
            runtime.force_full_redraw = true;
            runtime.toolbar_dirty = true;
        }
    }
    Ok(())
}

fn render_and_commit_frame(
    runtime: &mut ActiveRuntime,
    state: &mut WaylandState,
    qh: &QueueHandle<WaylandState>,
    slot_idx: usize,
) -> Result<()> {
    let force_full = runtime.force_full_redraw;
    runtime.force_full_redraw = false;
    let redraw_toolbar = force_full
        || runtime.toolbar_dirty
        || !matches!(runtime.pattern, LoadPattern::Partial);
    runtime.toolbar_dirty = false;

    if !runtime.paused || runtime.frame_seq == 0 {
        runtime.frame_seq += 1;
    }
    let frame_seq = runtime.frame_seq;
    let elapsed_ms = runtime.start_instant.elapsed().as_millis() as u64;

    let draw_start = Instant::now();
    let mut dirty = runtime.pattern_renderer.render(
        &mut runtime.shadow_buf,
        runtime.width,
        runtime.height,
        runtime.pattern,
        frame_seq,
        force_full,
    );

    let mod_hex = runtime
        .swapchain
        .as_ref()
        .map_or_else(|| "none".to_string(), |s| s.modifier_hex());
    let slot_count = runtime.swapchain.as_ref().map_or(0, |s| s.slot_count());
    let echo_age_ms = runtime
        .echo_last_at
        .map(|t| t.elapsed().as_millis() as u64);

    if runtime.show_graph {
        runtime
            .graph_history
            .copy_points_into(&mut runtime.graph_buf);
    }

    let snap = HudSnapshot {
        actual_mode: runtime.mode,
        pattern: runtime.pattern,
        width: runtime.width,
        height: runtime.height,
        pacing: runtime.pacing,
        target_fps: runtime.fps,
        paused: runtime.paused,
        frame_seq,
        elapsed_ms,
        draw_ms: runtime.last_draw_ms,
        upload_ms: runtime.last_upload_ms,
        commit_ms: runtime.last_commit_ms,
        wait_rel_ms: runtime.last_wait_rel_ms,
        frame_cb_ms: state.last_frame_cb_ms,
        app_fps: runtime.stats.current_app_fps(),
        stalls: runtime.stats.total_stalls(),
        modifier_hex: mod_hex,
        drm_node_label: &runtime.drm_node_label,
        slot_count,
        echo_count: runtime.echo_count,
        echo_polarity: runtime.echo_polarity,
        echo_last_label: &runtime.echo_last_label,
        echo_commit_latency_ms: runtime.echo_commit_latency_ms,
        echo_age_ms,
        status_warning: runtime.status_warning.as_deref(),
        redraw_toolbar,
        show_graph: runtime.show_graph,
        graph_points: &runtime.graph_buf,
    };

    let hud_dirty = render_hud(
        &mut runtime.shadow_buf,
        runtime.width,
        runtime.height,
        &snap,
        runtime.show_controls,
    );
    dirty.extend(hud_dirty);

    let draw_ms = draw_start.elapsed().as_secs_f64() * 1000.0;

    let full_rect = Rect::new(0, 0, runtime.width, runtime.height);
    if force_full {
        dirty = vec![full_rect];
    }
    runtime.dirty_history.record(frame_seq, dirty.clone());

    let upload_start = Instant::now();
    let sc = runtime.swapchain.as_mut().context("missing swapchain")?;
    let slot_last = sc.slot_last_frame(slot_idx);
    let rects_to_upload = runtime
        .dirty_history
        .rects_since(slot_last, frame_seq, full_rect);

    let wl_buffer = sc.upload_and_commit_prepare(
        slot_idx,
        &runtime.shadow_buf,
        &rects_to_upload,
        frame_seq,
    )?;
    let upload_ms = upload_start.elapsed().as_secs_f64() * 1000.0;

    let commit_start = Instant::now();
    let surface = state.surface.as_ref().context("missing wl_surface")?;
    surface.attach(Some(wl_buffer), 0, 0);

    for r in &dirty {
        if let Some(c) = r.clamp(runtime.width, runtime.height) {
            if state.compositor_version >= 4 {
                surface.damage_buffer(c.x as i32, c.y as i32, c.w as i32, c.h as i32);
            } else {
                surface.damage(c.x as i32, c.y as i32, c.w as i32, c.h as i32);
            }
        }
    }

    // Keep one passive wl_surface.frame probe in flight to measure compositor/waypipe RTT.
    if state.frame_cb_in_flight.is_none() {
        let _cb = surface.frame(qh, ());
        state.frame_cb_in_flight = Some(Instant::now());
    }

    surface.commit();
    let commit_ms = commit_start.elapsed().as_secs_f64() * 1000.0;

    if let Some(echo_at) = runtime.echo_pending_commit_since.take() {
        runtime.echo_commit_latency_ms = Some(echo_at.elapsed().as_secs_f64() * 1000.0);
    }

    runtime.last_draw_ms = draw_ms;
    runtime.last_upload_ms = upload_ms;
    runtime.last_commit_ms = commit_ms;

    let sample = FrameSample {
        draw_ms,
        upload_ms,
        commit_ms,
        wait_rel_ms: runtime.last_wait_rel_ms,
        frame_cb_ms: state.last_frame_cb_ms,
    };
    runtime.stats.record_frame(sample);
    runtime.graph_history.record_frame(sample);

    Ok(())
}
