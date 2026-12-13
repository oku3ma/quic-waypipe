use crate::cli::{BufferMode, LoadPattern, PacingMode, ResolutionPreset};
use crate::font::{draw_line, draw_text, draw_text_shadowed, fill_rect, stroke_rect, text_width};
use crate::metrics::{GraphPoint, GRAPH_HISTORY_LEN};
use crate::patterns::Rect;

pub const TOOLBAR_HEIGHT: u32 = 34;

/// Interactive action triggered by clicking a HUD button or pressing a shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudAction {
    SetMode(BufferMode),
    SetPattern(LoadPattern),
    SetResolution(ResolutionPreset),
    TogglePacing,
    TogglePause,
    ToggleGraph,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HudButton {
    pub rect: Rect,
    pub label: &'static str,
    pub active: bool,
    pub accent_color: u32,
    pub action: HudAction,
}

/// Snapshot of runtime benchmark metrics and state rendered onto the HUD.
#[derive(Debug, Clone)]
pub struct HudSnapshot<'a> {
    pub actual_mode: BufferMode,
    pub pattern: LoadPattern,
    pub width: u32,
    pub height: u32,
    pub pacing: PacingMode,
    pub target_fps: u32,
    pub paused: bool,
    pub frame_seq: u64,
    pub elapsed_ms: u64,
    pub draw_ms: f64,
    pub upload_ms: f64,
    pub commit_ms: f64,
    pub wait_rel_ms: f64,
    pub frame_cb_ms: Option<f64>,
    pub app_fps: f64,
    pub stalls: u64,
    pub modifier_hex: String,
    pub drm_node_label: &'a str,
    pub slot_count: usize,
    pub echo_count: u64,
    pub echo_polarity: bool,
    pub echo_last_label: &'a str,
    pub echo_commit_latency_ms: Option<f64>,
    pub echo_age_ms: Option<u64>,
    pub status_warning: Option<&'a str>,
    pub redraw_toolbar: bool,
    pub show_graph: bool,
    pub graph_points: &'a [GraphPoint],
}

/// Computed rectangles for all HUD panels so `Partial` mode only damages HUD + scroll band.
#[derive(Debug, Clone)]
pub struct HudLayout {
    pub toolbar_rect: Option<Rect>,
    pub counter_rect: Rect,
    pub timing_rect: Rect,
    pub echo_rect: Rect,
    pub sweep_rect: Rect,
    pub graph_rect: Option<Rect>,
}

impl HudLayout {
    pub fn compute(width: u32, height: u32, show_controls: bool, show_graph: bool) -> Self {
        let pad = 10u32;
        let toolbar_rect = if show_controls && height >= 200 {
            Some(Rect::new(0, 0, width, TOOLBAR_HEIGHT))
        } else {
            None
        };
        let top_y = toolbar_rect.map_or(8, |r| r.h + 6);
        let avail_w = width.saturating_sub(pad * 2);
        let gap = 8u32;

        let panel_h = if height >= 540 { 88 } else { 76 };
        let counter_w = ((avail_w * 33) / 100).max(200);
        let echo_w = ((avail_w * 23) / 100).max(160);
        let timing_w = avail_w
            .saturating_sub(counter_w + echo_w + gap * 2)
            .max(200);

        let counter_rect = Rect::new(pad, top_y, counter_w, panel_h);
        let timing_rect = Rect::new(pad + counter_w + gap, top_y, timing_w, panel_h);
        let echo_rect = Rect::new(
            pad + counter_w + gap + timing_w + gap,
            top_y,
            width.saturating_sub(pad * 2 + counter_w + gap + timing_w + gap).max(120),
            panel_h,
        );

        let sweep_y = top_y + panel_h + 8;
        let sweep_rect = Rect::new(pad, sweep_y, avail_w, 40);

        let graph_rect = if show_graph && height >= 360 && avail_w >= 320 {
            let graph_h = if height >= 540 { 132 } else { 96 };
            Some(Rect::new(
                pad,
                height.saturating_sub(graph_h + pad),
                avail_w,
                graph_h,
            ))
        } else {
            None
        };

        Self {
            toolbar_rect,
            counter_rect,
            timing_rect,
            echo_rect,
            sweep_rect,
            graph_rect,
        }
    }

    pub fn dirty_rects(&self, include_toolbar: bool) -> Vec<Rect> {
        let mut rects = Vec::with_capacity(6);
        if include_toolbar {
            if let Some(tb) = self.toolbar_rect {
                rects.push(tb);
            }
        }
        rects.push(self.counter_rect);
        rects.push(self.timing_rect);
        rects.push(self.echo_rect);
        rects.push(self.sweep_rect);
        if let Some(gr) = self.graph_rect {
            rects.push(gr);
        }
        rects
    }
}

/// Build the clickable toolbar button layout for the current window width and state.
#[allow(clippy::too_many_arguments)]
pub fn layout_buttons(
    width: u32,
    show_controls: bool,
    actual_mode: BufferMode,
    pattern: LoadPattern,
    pacing: PacingMode,
    paused: bool,
    show_graph: bool,
    current_dims: (u32, u32),
) -> Vec<HudButton> {
    if !show_controls || width < 480 {
        return Vec::new();
    }

    let specs: [(&str, bool, u32, HudAction); 12] = [
        (
            "1:XR24",
            actual_mode == BufferMode::DmabufXr24,
            0xFF2E_A043,
            HudAction::SetMode(BufferMode::DmabufXr24),
        ),
        (
            "2:AR24",
            actual_mode == BufferMode::DmabufAr24,
            0xFFD9_7706,
            HudAction::SetMode(BufferMode::DmabufAr24),
        ),
        (
            "3:SHM",
            actual_mode == BufferMode::Shm,
            0xFF02_84C7,
            HudAction::SetMode(BufferMode::Shm),
        ),
        (
            "Q:PLM",
            pattern == LoadPattern::Plasma,
            0xFF7C_3AED,
            HudAction::SetPattern(LoadPattern::Plasma),
        ),
        (
            "W:ENT",
            pattern == LoadPattern::Entropy,
            0xFFDB_2777,
            HudAction::SetPattern(LoadPattern::Entropy),
        ),
        (
            "E:PRT",
            pattern == LoadPattern::Partial,
            0xFF0D_9488,
            HudAction::SetPattern(LoadPattern::Partial),
        ),
        (
            "800",
            current_dims == (800, 600),
            0xFF25_63EB,
            HudAction::SetResolution(ResolutionPreset::Svga800x600),
        ),
        (
            "720p",
            current_dims == (1280, 720),
            0xFF25_63EB,
            HudAction::SetResolution(ResolutionPreset::Hd1280x720),
        ),
        (
            "1080p",
            current_dims == (1920, 1080),
            0xFF25_63EB,
            HudAction::SetResolution(ResolutionPreset::Fhd1920x1080),
        ),
        (
            if pacing == PacingMode::Fixed {
                "V:FIX"
            } else {
                "V:FCB"
            },
            pacing == PacingMode::FrameCallback,
            0xFF4F_46E5,
            HudAction::TogglePacing,
        ),
        (
            if paused { "P:PAU" } else { "P:RUN" },
            paused,
            0xFFDC_2626,
            HudAction::TogglePause,
        ),
        (
            "G:GRF",
            show_graph,
            0xFF08_91B2,
            HudAction::ToggleGraph,
        ),
    ];

    let mut buttons = Vec::with_capacity(specs.len());
    let mut x = 8u32;
    let gap = 4u32;
    let btn_h = 24u32;
    let y = (TOOLBAR_HEIGHT - btn_h) / 2;

    for (idx, (label, active, accent_color, action)) in specs.into_iter().enumerate() {
        let w = (text_width(label, 1) + 12).max(38);
        if x + w + 4 > width {
            break;
        }
        buttons.push(HudButton {
            rect: Rect::new(x, y, w, btn_h),
            label,
            active,
            accent_color,
            action,
        });
        x += w + gap;
        if idx == 2 || idx == 5 || idx == 8 {
            x += 4;
        }
    }

    buttons
}

/// Hit-test pointer coordinates `(x, y)` against HUD buttons.
pub fn hit_test_buttons(x: f64, y: f64, buttons: &[HudButton]) -> Option<HudAction> {
    if x < 0.0 || y < 0.0 {
        return None;
    }
    let px = x as u32;
    let py = y as u32;
    for btn in buttons {
        if px >= btn.rect.x
            && px < btn.rect.x + btn.rect.w
            && py >= btn.rect.y
            && py < btn.rect.y + btn.rect.h
        {
            return Some(btn.action);
        }
    }
    None
}

/// Returns `true` when clicking empty space on the top toolbar should start an interactive window drag.
pub fn is_header_drag_area(x: f64, y: f64, width: u32, show_controls: bool, buttons: &[HudButton]) -> bool {
    if !show_controls || y < 0.0 || y >= TOOLBAR_HEIGHT as f64 || x < 0.0 || x >= width as f64 {
        return false;
    }
    hit_test_buttons(x, y, buttons).is_none()
}

/// Compute 0..59 sweep slot index for frame-based and wall-clock reference cursors.
#[inline]
pub fn sweep_indices(frame_seq: u64, elapsed_ms: u64) -> (u32, u32) {
    let frame_slot = (frame_seq % 60) as u32;
    let wall_slot = ((elapsed_ms % 1000) * 60 / 1000) as u32;
    (frame_slot, wall_slot)
}

/// Render the full diagnostic HUD onto `buf` and return exact damaged rectangles.
pub fn render_hud(
    buf: &mut [u32],
    width: u32,
    height: u32,
    snap: &HudSnapshot<'_>,
    show_controls: bool,
) -> Vec<Rect> {
    if width < 320 || height < 200 || buf.len() < (width as usize) * (height as usize) {
        return Vec::new();
    }

    let layout = HudLayout::compute(width, height, show_controls, snap.show_graph);
    let mut dirty = layout.dirty_rects(snap.redraw_toolbar);

    // 1. Optional Top Control Toolbar (redrawn on full-screen updates or state changes)
    if snap.redraw_toolbar {
        if let Some(tb) = layout.toolbar_rect {
            fill_rect(buf, width, height, tb.x as i32, tb.y as i32, tb.w as i32, tb.h as i32, 0xFF14_1922);
            fill_rect(buf, width, height, 0, (tb.h - 1) as i32, width as i32, 1, 0xFF33_4155);

            let buttons = layout_buttons(
                width,
                show_controls,
                snap.actual_mode,
                snap.pattern,
                snap.pacing,
                snap.paused,
                snap.show_graph,
                (snap.width, snap.height),
            );
            for btn in &buttons {
                let bg = if btn.active { btn.accent_color } else { 0xFF22_2A38 };
                let border = if btn.active { 0xFFFF_FFFF } else { 0xFF47_5569 };
                fill_rect(
                    buf,
                    width,
                    height,
                    btn.rect.x as i32,
                    btn.rect.y as i32,
                    btn.rect.w as i32,
                    btn.rect.h as i32,
                    bg,
                );
                stroke_rect(
                    buf,
                    width,
                    height,
                    btn.rect.x as i32,
                    btn.rect.y as i32,
                    btn.rect.w as i32,
                    btn.rect.h as i32,
                    1,
                    border,
                );
                let tx = btn.rect.x as i32 + ((btn.rect.w as i32 - text_width(btn.label, 1) as i32) / 2);
                let ty = btn.rect.y as i32 + ((btn.rect.h as i32 - 8) / 2);
                draw_text(buf, width, height, tx, ty, btn.label, 1, 0xFFFF_FFFF);
            }
        }
    }

    // 2. Top-Left Large Frame Counter & Elapsed ms + Parity Square
    {
        let r = layout.counter_rect;
        fill_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, 0xFF0E_131C);
        stroke_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, 1, 0xFF3B_82F6);

        let frame_str = format!("#{:06}", snap.frame_seq);
        let num_scale = if r.w >= 340 { 4 } else { 3 };
        draw_text_shadowed(
            buf,
            width,
            height,
            r.x as i32 + 10,
            r.y as i32 + 10,
            &frame_str,
            num_scale,
            0xFFF8_FAFC,
            0xFF00_0000,
        );

        // Alternating per-frame parity marker in top-right of counter panel.
        let parity_size = 20;
        let parity_x = (r.x + r.w) as i32 - parity_size - 10;
        let parity_y = r.y as i32 + 10;
        let parity_color = if (snap.frame_seq & 1) == 0 {
            0xFF22_D3EE
        } else {
            0xFFF4_3F5E
        };
        fill_rect(buf, width, height, parity_x, parity_y, parity_size, parity_size, parity_color);
        stroke_rect(buf, width, height, parity_x, parity_y, parity_size, parity_size, 1, 0xFFFF_FFFF);

        let secs = snap.elapsed_ms / 1000;
        let ms = snap.elapsed_ms % 1000;
        let elapsed_str = format!("{secs:04}.{ms:03}s  ({} ms)", snap.elapsed_ms);
        draw_text_shadowed(
            buf,
            width,
            height,
            r.x as i32 + 10,
            r.y as i32 + (r.h as i32) - 24,
            &elapsed_str,
            2,
            0xFF38_BDF8,
            0xFF00_0000,
        );
    }

    // 3. Top-Center Server Timing & Buffer Mode Diagnostics
    {
        let r = layout.timing_rect;
        let mode_border = match snap.actual_mode {
            BufferMode::DmabufXr24 => 0xFF2E_A043,
            BufferMode::DmabufAr24 => 0xFFF5_9E0B,
            BufferMode::Shm => 0xFF06_B6D4,
        };
        fill_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, 0xFF0E_131C);
        stroke_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, 2, mode_border);

        let budget_ms = 1000.0 / (snap.target_fps.max(1) as f64);
        let total_ms = snap.draw_ms + snap.upload_ms + snap.commit_ms;
        let (status_label, status_bg) = if snap.paused {
            ("PAUSED", 0xFF64_748B)
        } else if snap.wait_rel_ms > 2.0 {
            ("WAIT_REL", 0xFFD9_7706)
        } else if total_ms > budget_ms {
            ("APP SLOW", 0xFFDC_2626)
        } else {
            ("APP OK", 0xFF16_A34A)
        };

        // Status pill
        let pill_w = text_width(status_label, 1) + 12;
        fill_rect(buf, width, height, r.x as i32 + 8, r.y as i32 + 7, pill_w as i32, 16, status_bg);
        draw_text(buf, width, height, r.x as i32 + 14, r.y as i32 + 11, status_label, 1, 0xFFFF_FFFF);

        // Prominent Mode Badge (clearly highlights Mode B AR24 without rounded corners!)
        let mode_text = snap.actual_mode.detail_label();
        let mode_pill_x = r.x as i32 + pill_w as i32 + 14;
        let mode_pill_w = (text_width(mode_text, 1) + 10).min(r.w.saturating_sub(pill_w + 22));
        fill_rect(buf, width, height, mode_pill_x, r.y as i32 + 7, mode_pill_w as i32, 16, mode_border);
        draw_text(buf, width, height, mode_pill_x + 5, r.y as i32 + 11, mode_text, 1, 0xFF00_0000);

        let line2 = format!(
            "DRAW:{:.1} UPL:{:.1} CMT:{:.1} TOT:{:.1}/{:.1}ms",
            snap.draw_ms, snap.upload_ms, snap.commit_ms, total_ms, budget_ms
        );
        draw_text(buf, width, height, r.x as i32 + 8, r.y as i32 + 30, &line2, 1, 0xFFE2_E8F0);

        let fcb_str = match snap.frame_cb_ms {
            Some(ms) => format!("{ms:.1}ms"),
            None => "--".to_string(),
        };
        let line3 = format!(
            "FPS:{:.1}/{} WAIT:{:.1}ms FCB:{} STALL:{}",
            snap.app_fps, snap.target_fps, snap.wait_rel_ms, fcb_str, snap.stalls
        );
        draw_text(buf, width, height, r.x as i32 + 8, r.y as i32 + 45, &line3, 1, 0xFF93_C5FD);

        let line4 = if let Some(warn) = snap.status_warning {
            format!("WARN: {warn}")
        } else {
            format!(
                "{}x{} {}buf mod={} [{}] {}",
                snap.width,
                snap.height,
                snap.slot_count,
                snap.modifier_hex,
                snap.drm_node_label,
                snap.pattern.label()
            )
        };
        let line4_color = if snap.status_warning.is_some() {
            0xFFFBBF24
        } else {
            0xFF94_A3B8
        };
        draw_text(buf, width, height, r.x as i32 + 8, r.y as i32 + 61, &line4, 1, line4_color);
    }

    // 4. Top-Right Input Echo Panel (+ optional perimeter flash border)
    {
        let r = layout.echo_rect;
        let (bg, fg, sub_fg) = if snap.echo_polarity {
            (0xFFFA_CC15, 0xFF09_0D16, 0xFF1E_293B)
        } else {
            (0xFF0F_172A, 0xFF38_BDF8, 0xFFCB_D5E1)
        };
        fill_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, bg);
        stroke_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, 2, fg);

        let title = format!("ECHO #{:04}", snap.echo_count);
        draw_text(buf, width, height, r.x as i32 + 8, r.y as i32 + 10, &title, 2, fg);

        let key_line = format!("IN: {}", snap.echo_last_label);
        draw_text(buf, width, height, r.x as i32 + 8, r.y as i32 + 34, &key_line, 1, fg);

        let lat_str = match snap.echo_commit_latency_ms {
            Some(ms) => format!("dCMT:{ms:.1}ms"),
            None => "dCMT:--".to_string(),
        };
        let age_str = match snap.echo_age_ms {
            Some(ms) => format!("AGE:{ms}ms"),
            None => "AGE:--".to_string(),
        };
        let timing_line = format!("{lat_str} {age_str}");
        draw_text(buf, width, height, r.x as i32 + 8, r.y as i32 + 50, &timing_line, 1, sub_fg);
        draw_text(
            buf,
            width,
            height,
            r.x as i32 + 8,
            r.y as i32 + 66,
            "SPACE/CLICK=FLIP",
            1,
            sub_fg,
        );
    }

    // 5. 60-Step Sweep Bar (Visual Metronome)
    {
        let r = layout.sweep_rect;
        fill_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, 0xFF0B_1018);
        stroke_rect(buf, width, height, r.x as i32, r.y as i32, r.w as i32, r.h as i32, 1, 0xFF47_5569);

        let (frame_slot, wall_slot) = sweep_indices(snap.frame_seq, snap.elapsed_ms);
        let inner_x = r.x + 6;
        let inner_w = r.w.saturating_sub(12);
        let cell_y = r.y + 4;
        let cell_h = 20u32;

        for idx in 0..60u32 {
            let cx0 = inner_x + (idx * inner_w) / 60;
            let cx1 = inner_x + ((idx + 1) * inner_w) / 60;
            let cw = cx1.saturating_sub(cx0).saturating_sub(1).max(1);

            let dist = (frame_slot + 60 - idx) % 60;
            let cell_color = match dist {
                0 => 0xFFFF_FFFF,
                1 => 0xFF4A_DE80,
                2 => 0xFF22_C55E,
                3 => 0xFF15_803D,
                _ => {
                    if idx % 10 == 0 {
                        0xFF33_4155
                    } else {
                        0xFF1E_293B
                    }
                }
            };
            fill_rect(buf, width, height, cx0 as i32, cell_y as i32, cw as i32, cell_h as i32, cell_color);
        }

        // Wall-clock 1-second reference marker directly below the 60-step bar.
        let wx0 = inner_x + (wall_slot * inner_w) / 60;
        let wx1 = inner_x + ((wall_slot + 1) * inner_w) / 60;
        let ww = wx1.saturating_sub(wx0).max(4);
        fill_rect(buf, width, height, wx0 as i32, (r.y + 27) as i32, ww as i32, 6, 0xFF22_D3EE);
    }

    // 6. High-contrast perimeter flash for 150ms after input echo event.
    if snap.echo_age_ms.is_some_and(|age| age < 150) {
        let flash_color = if snap.echo_polarity {
            0xFFFA_CC15
        } else {
            0xFF22_D3EE
        };
        let t = 4i32;
        fill_rect(buf, width, height, 0, 0, width as i32, t, flash_color);
        fill_rect(buf, width, height, 0, height as i32 - t, width as i32, t, flash_color);
        fill_rect(buf, width, height, 0, t, t, height as i32 - 2 * t, flash_color);
        fill_rect(buf, width, height, width as i32 - t, t, t, height as i32 - 2 * t, flash_color);

        dirty.push(Rect::new(0, 0, width, t as u32));
        dirty.push(Rect::new(0, height.saturating_sub(t as u32), width, t as u32));
        dirty.push(Rect::new(0, t as u32, t as u32, height.saturating_sub(2 * t as u32)));
        dirty.push(Rect::new(
            width.saturating_sub(t as u32),
            t as u32,
            t as u32,
            height.saturating_sub(2 * t as u32),
        ));
    }

    // 7. Rolling 10-second 4-metric graph panel (FPS, FCB, WAIT, TOT)
    if let Some(gr) = layout.graph_rect {
        render_graph_panel(
            buf,
            width,
            height,
            gr,
            snap.graph_points,
            snap.target_fps,
        );
    }

    dirty
}

fn nice_axis_max(raw_max: f64, floor: f64) -> f64 {
    let target = raw_max.max(floor);
    if target <= 10.0 {
        10.0
    } else if target <= 20.0 {
        20.0
    } else if target <= 50.0 {
        (target / 10.0).ceil() * 10.0
    } else if target <= 200.0 {
        (target / 20.0).ceil() * 20.0
    } else {
        (target / 50.0).ceil() * 50.0
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_series_subplot(
    buf: &mut [u32],
    buf_w: u32,
    buf_h: u32,
    rect: Rect,
    header: &str,
    max_label: &str,
    color: u32,
    y_max: f64,
    ref_line: Option<f64>,
    values: impl Iterator<Item = Option<f64>>,
    point_count: usize,
) {
    fill_rect(
        buf,
        buf_w,
        buf_h,
        rect.x as i32,
        rect.y as i32,
        rect.w as i32,
        rect.h as i32,
        0xFF0E_131C,
    );
    stroke_rect(
        buf,
        buf_w,
        buf_h,
        rect.x as i32,
        rect.y as i32,
        rect.w as i32,
        rect.h as i32,
        1,
        0xFF33_4155,
    );

    draw_text(
        buf,
        buf_w,
        buf_h,
        rect.x as i32 + 6,
        rect.y as i32 + 5,
        header,
        1,
        color,
    );
    let max_w = text_width(max_label, 1) as i32;
    if rect.w as i32 > text_width(header, 1) as i32 + max_w + 16 {
        draw_text(
            buf,
            buf_w,
            buf_h,
            rect.x as i32 + rect.w as i32 - max_w - 6,
            rect.y as i32 + 5,
            max_label,
            1,
            0xFF64_748B,
        );
    }

    let plot_x = rect.x as i32 + 6;
    let plot_y = rect.y as i32 + 18;
    let plot_w = (rect.w as i32 - 12).max(10);
    let plot_h = (rect.h as i32 - 30).max(10);
    let bottom_y = plot_y + plot_h - 1;

    // Baseline and mid grid line
    fill_rect(buf, buf_w, buf_h, plot_x, bottom_y, plot_w, 1, 0xFF1E_293B);
    fill_rect(
        buf,
        buf_w,
        buf_h,
        plot_x,
        plot_y + plot_h / 2,
        plot_w,
        1,
        0xFF16_1E2B,
    );

    if let Some(ref_val) = ref_line {
        if ref_val > 0.0 && ref_val <= y_max {
            let ratio = (ref_val / y_max).clamp(0.0, 1.0);
            let ry = bottom_y - ((ratio * (plot_h - 1) as f64).round() as i32);
            let mut dash_x = plot_x;
            while dash_x < plot_x + plot_w {
                let seg = 4.min(plot_x + plot_w - dash_x);
                fill_rect(buf, buf_w, buf_h, dash_x, ry, seg, 1, 0xFF47_5569);
                dash_x += 8;
            }
        }
    }

    let cap = GRAPH_HISTORY_LEN.max(2);
    let offset = cap.saturating_sub(point_count);
    let mut prev: Option<(i32, i32)> = None;

    for (idx, opt_val) in values.enumerate() {
        let slot = offset + idx;
        let px = plot_x + ((slot as i32) * (plot_w - 1)) / ((cap - 1) as i32);
        if let Some(val) = opt_val {
            let norm = (val / y_max.max(1e-3)).clamp(0.0, 1.0);
            let py = bottom_y - ((norm * (plot_h - 1) as f64).round() as i32);
            if let Some((lx, ly)) = prev {
                draw_line(buf, buf_w, buf_h, lx, ly, px, py, color);
                if ly > plot_y && py > plot_y {
                    draw_line(buf, buf_w, buf_h, lx, ly - 1, px, py - 1, color);
                }
            } else {
                fill_rect(buf, buf_w, buf_h, px, py, 2, 2, color);
            }
            prev = Some((px, py));
        } else {
            prev = None;
        }
    }

    let foot_y = rect.y as i32 + rect.h as i32 - 10;
    draw_text(buf, buf_w, buf_h, plot_x, foot_y, "-10s", 1, 0xFF47_5569);
    let zero_w = text_width("0s", 1) as i32;
    draw_text(
        buf,
        buf_w,
        buf_h,
        plot_x + plot_w - zero_w,
        foot_y,
        "0s",
        1,
        0xFF47_5569,
    );
}

fn render_graph_panel(
    buf: &mut [u32],
    width: u32,
    height: u32,
    r: Rect,
    points: &[GraphPoint],
    target_fps: u32,
) {
    fill_rect(
        buf,
        width,
        height,
        r.x as i32,
        r.y as i32,
        r.w as i32,
        r.h as i32,
        0xFF0B_1018,
    );
    stroke_rect(
        buf,
        width,
        height,
        r.x as i32,
        r.y as i32,
        r.w as i32,
        r.h as i32,
        1,
        0xFF33_4155,
    );

    let pad = 6u32;
    let gap = 6u32;
    let inner_w = r.w.saturating_sub(pad * 2 + gap * 3);
    let cell_w = (inner_w / 4).max(40);
    let cell_h = r.h.saturating_sub(pad * 2).max(40);
    let cell_y = r.y + pad;

    let budget_ms = 1000.0 / (target_fps.max(1) as f64);
    let last = points.last().copied().unwrap_or_default();

    let fps_peak = points.iter().map(|p| p.fps).fold(0.0f64, f64::max);
    let fps_max = nice_axis_max(fps_peak.max(target_fps as f64), 30.0);

    let fcb_peak = points
        .iter()
        .filter_map(|p| p.fcb_ms)
        .fold(0.0f64, f64::max);
    let fcb_max = nice_axis_max(fcb_peak, budget_ms.max(20.0));

    let wait_peak = points.iter().map(|p| p.wait_ms).fold(0.0f64, f64::max);
    let wait_max = nice_axis_max(wait_peak, 10.0);

    let tot_peak = points.iter().map(|p| p.tot_ms).fold(0.0f64, f64::max);
    let tot_max = nice_axis_max(tot_peak, (budget_ms * 1.2).max(20.0));

    let fps_hdr = format!("FPS:{:.1}", last.fps);
    let fcb_hdr = match last.fcb_ms {
        Some(v) => format!("FCB:{v:.1}ms"),
        None => "FCB:--".to_string(),
    };
    let wait_hdr = format!("WAIT:{:.1}ms", last.wait_ms);
    let tot_hdr = format!("TOT:{:.1}ms", last.tot_ms);

    let fps_max_lbl = format!("{fps_max:.0}");
    let fcb_max_lbl = format!("{fcb_max:.0}ms");
    let wait_max_lbl = format!("{wait_max:.0}ms");
    let tot_max_lbl = format!("{tot_max:.0}ms");

    let x0 = r.x + pad;
    let rect0 = Rect::new(x0, cell_y, cell_w, cell_h);
    let rect1 = Rect::new(x0 + (cell_w + gap), cell_y, cell_w, cell_h);
    let rect2 = Rect::new(x0 + (cell_w + gap) * 2, cell_y, cell_w, cell_h);
    let rect3 = Rect::new(
        x0 + (cell_w + gap) * 3,
        cell_y,
        r.x + r.w - pad - (x0 + (cell_w + gap) * 3),
        cell_h,
    );

    let n = points.len();
    draw_series_subplot(
        buf,
        width,
        height,
        rect0,
        &fps_hdr,
        &fps_max_lbl,
        0xFF4A_DE80,
        fps_max,
        Some(target_fps as f64),
        points.iter().map(|p| Some(p.fps)),
        n,
    );
    draw_series_subplot(
        buf,
        width,
        height,
        rect1,
        &fcb_hdr,
        &fcb_max_lbl,
        0xFF38_BDF8,
        fcb_max,
        Some(budget_ms),
        points.iter().map(|p| p.fcb_ms),
        n,
    );
    draw_series_subplot(
        buf,
        width,
        height,
        rect2,
        &wait_hdr,
        &wait_max_lbl,
        0xFFF5_9E0B,
        wait_max,
        Some(2.0),
        points.iter().map(|p| Some(p.wait_ms)),
        n,
    );
    draw_series_subplot(
        buf,
        width,
        height,
        rect3,
        &tot_hdr,
        &tot_max_lbl,
        0xFFC0_84FC,
        tot_max,
        Some(budget_ms),
        points.iter().map(|p| Some(p.tot_ms)),
        n,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toolbar_hit_testing_detects_mode_and_pattern_buttons() {
        let buttons = layout_buttons(
            1280,
            true,
            BufferMode::DmabufXr24,
            LoadPattern::Plasma,
            PacingMode::Fixed,
            false,
            true,
            (1280, 720),
        );
        assert_eq!(buttons.len(), 12);

        let ar24_btn = buttons
            .iter()
            .find(|b| b.action == HudAction::SetMode(BufferMode::DmabufAr24))
            .expect("AR24 button exists");
        let cx = (ar24_btn.rect.x + ar24_btn.rect.w / 2) as f64;
        let cy = (ar24_btn.rect.y + ar24_btn.rect.h / 2) as f64;
        assert_eq!(
            hit_test_buttons(cx, cy, &buttons),
            Some(HudAction::SetMode(BufferMode::DmabufAr24))
        );
        let graph_btn = buttons
            .iter()
            .find(|b| b.action == HudAction::ToggleGraph)
            .expect("G:GRF button exists");
        assert!(graph_btn.active);
        let gx = (graph_btn.rect.x + graph_btn.rect.w / 2) as f64;
        let gy = (graph_btn.rect.y + graph_btn.rect.h / 2) as f64;
        assert_eq!(hit_test_buttons(gx, gy, &buttons), Some(HudAction::ToggleGraph));
        assert!(is_header_drag_area(1260.0, 10.0, 1280, true, &buttons));
        assert!(!is_header_drag_area(cx, cy, 1280, true, &buttons));
    }

    #[test]
    fn hud_graph_renders_without_overlapping_partial_band() {
        for (w, h) in [(800u32, 600u32), (1280u32, 720u32)] {
            let layout = HudLayout::compute(w, h, true, true);
            let graph_rect = layout.graph_rect.expect("graph rect present");
            let band = crate::patterns::PatternRenderer::partial_band_rect(w, h);
            assert!(
                band.y + band.h < graph_rect.y,
                "partial band ({}) overlaps graph ({}) at {}x{}",
                band.y + band.h,
                graph_rect.y,
                w,
                h
            );

            let mut buf = vec![0xFF00_0000u32; (w * h) as usize];
            let pts: Vec<GraphPoint> = (0..50)
                .map(|i| GraphPoint {
                    fps: 55.0 + (i % 5) as f64,
                    fcb_ms: Some(8.0 + (i % 4) as f64),
                    wait_ms: if i == 20 { 5.0 } else { 0.0 },
                    tot_ms: 4.0 + (i % 3) as f64,
                })
                .collect();
            let snap = HudSnapshot {
                actual_mode: BufferMode::DmabufXr24,
                pattern: LoadPattern::Partial,
                width: w,
                height: h,
                pacing: PacingMode::Fixed,
                target_fps: 60,
                paused: false,
                frame_seq: 50,
                elapsed_ms: 5000,
                draw_ms: 2.0,
                upload_ms: 0.3,
                commit_ms: 0.1,
                wait_rel_ms: 0.0,
                frame_cb_ms: Some(8.0),
                app_fps: 60.0,
                stalls: 0,
                modifier_hex: "0x0".to_string(),
                drm_node_label: "renderD128",
                slot_count: 3,
                echo_count: 0,
                echo_polarity: false,
                echo_last_label: "NONE",
                echo_commit_latency_ms: None,
                echo_age_ms: None,
                status_warning: None,
                redraw_toolbar: true,
                show_graph: true,
                graph_points: &pts,
            };
            let dirty = render_hud(&mut buf, w, h, &snap, true);
            assert!(dirty.contains(&graph_rect));
        }
    }

    #[test]
    fn sweep_indices_wrap_at_60_and_1000ms() {
        assert_eq!(sweep_indices(0, 0), (0, 0));
        assert_eq!(sweep_indices(59, 999), (59, 59));
        assert_eq!(sweep_indices(60, 1000), (0, 0));
        assert_eq!(sweep_indices(90, 500), (30, 30));
    }
}
