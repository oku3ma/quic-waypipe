use std::collections::VecDeque;
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::ptr;

use anyhow::{bail, Context, Result};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{Format as ShmFormat, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Connection, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::Flags as DmabufFlags;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;

use crate::cli::BufferMode;
use crate::gbm::{GbmBo, GbmDevice};
use crate::patterns::Rect;
use crate::wayland::WaylandState;

pub const SWAPCHAIN_SLOTS: usize = 3;
const DIRTY_HISTORY_CAP: usize = 16;

/// Tracks recent per-frame dirty rectangles so triple-buffered slots stay coherent without ghosting
/// while `wl_surface.damage_buffer` receives only the current frame's delta.
pub struct DirtyHistory {
    entries: VecDeque<(u64, Vec<Rect>)>,
}

impl Default for DirtyHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl DirtyHistory {
    pub fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(DIRTY_HISTORY_CAP),
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn record(&mut self, frame_seq: u64, rects: Vec<Rect>) {
        if self.entries.len() == DIRTY_HISTORY_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back((frame_seq, rects));
    }

    /// Return all dirty rectangles that must be copied into a slot last written at `slot_last_frame`.
    pub fn rects_since(
        &self,
        slot_last_frame: u64,
        current_frame: u64,
        full_rect: Rect,
    ) -> Vec<Rect> {
        if slot_last_frame == 0 || current_frame <= slot_last_frame {
            return vec![full_rect];
        }
        let oldest_kept = self.entries.front().map(|(seq, _)| *seq).unwrap_or(u64::MAX);
        if slot_last_frame + 1 < oldest_kept {
            return vec![full_rect];
        }

        let mut merged = Vec::new();
        for (seq, rects) in &self.entries {
            if *seq > slot_last_frame && *seq <= current_frame {
                for &r in rects {
                    if r.w == full_rect.w && r.h == full_rect.h && r.x == 0 && r.y == 0 {
                        return vec![full_rect];
                    }
                    merged.push(r);
                }
            }
        }
        if merged.is_empty() {
            vec![full_rect]
        } else {
            merged
        }
    }
}

struct ShmSlot {
    _fd: OwnedFd,
    ptr: *mut u8,
    len: usize,
    stride: u32,
    pool: WlShmPool,
    buffer: WlBuffer,
    busy: bool,
    last_frame_id: u64,
}

impl ShmSlot {
    fn create(
        shm: &WlShm,
        qh: &QueueHandle<WaylandState>,
        width: u32,
        height: u32,
        generation: u64,
        slot_idx: usize,
    ) -> Result<Self> {
        let stride = width * 4;
        let len = (stride as usize) * (height as usize);
        let name = CString::new(format!("qwp-bench-{generation}-{slot_idx}"))?;
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error()).context("memfd_create failed");
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error()).context("ftruncate on memfd failed");
        }

        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mmap on memfd failed");
        }

        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            ShmFormat::Xrgb8888,
            qh,
            (),
        );

        Ok(Self {
            _fd: fd,
            ptr: ptr as *mut u8,
            len,
            stride,
            pool,
            buffer,
            busy: false,
            last_frame_id: 0,
        })
    }

    fn upload_rects(
        &mut self,
        src: &[u32],
        width: u32,
        height: u32,
        rects: &[Rect],
    ) {
        let src_stride_px = width as usize;
        let dst_stride = self.stride as usize;

        for rect in rects {
            let Some(clamped) = rect.clamp(width, height) else {
                continue;
            };
            let rx = clamped.x as usize;
            let ry = clamped.y as usize;
            let rw = clamped.w as usize;
            let rh = clamped.h as usize;

            if rx == 0 && rw == src_stride_px && dst_stride == rw * 4 && ry + rh <= height as usize
            {
                let start_px = ry * src_stride_px;
                let total_bytes = rh * rw * 4;
                unsafe {
                    let src_ptr = src.as_ptr().add(start_px) as *const u8;
                    let dst_ptr = self.ptr.add(ry * dst_stride);
                    ptr::copy_nonoverlapping(src_ptr, dst_ptr, total_bytes);
                }
            } else {
                let row_bytes = rw * 4;
                for row in 0..rh {
                    let y = ry + row;
                    unsafe {
                        let src_ptr = src.as_ptr().add(y * src_stride_px + rx) as *const u8;
                        let dst_ptr = self.ptr.add(y * dst_stride + rx * 4);
                        ptr::copy_nonoverlapping(src_ptr, dst_ptr, row_bytes);
                    }
                }
            }
        }
    }

    fn destroy(self) {
        self.buffer.destroy();
        self.pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

struct DmabufSlot {
    bo: GbmBo,
    buffer: WlBuffer,
    busy: bool,
    last_frame_id: u64,
}

impl DmabufSlot {
    #[allow(clippy::too_many_arguments)]
    fn create(
        dmabuf: &ZwpLinuxDmabufV1,
        gbm: &GbmDevice,
        allowed_modifiers: &[u64],
        fourcc: u32,
        width: u32,
        height: u32,
        generation: u64,
        slot_idx: usize,
        state: &mut WaylandState,
        event_queue: &mut EventQueue<WaylandState>,
    ) -> Result<Self> {
        let bo = gbm.create_bo(width, height, fourcc, allowed_modifiers)?;
        let planes = bo.export_planes()?;
        let qh = event_queue.handle();

        state.pending_dmabuf_create = Some(Ok(None));
        let params = dmabuf.create_params(&qh, (generation, slot_idx));
        for plane in &planes {
            let mod_hi = (plane.modifier >> 32) as u32;
            let mod_lo = (plane.modifier & 0xFFFF_FFFF) as u32;
            params.add(
                plane.fd.as_fd(),
                plane.plane_idx,
                plane.offset,
                plane.stride,
                mod_hi,
                mod_lo,
            );
        }
        params.create(
            width as i32,
            height as i32,
            fourcc,
            DmabufFlags::empty(),
        );

        event_queue
            .roundtrip(state)
            .context("roundtrip during zwp_linux_buffer_params_v1::create failed")?;

        let result = state
            .pending_dmabuf_create
            .take()
            .unwrap_or(Err("compositor did not respond to dmabuf buffer creation".into()));

        match result {
            Ok(Some(buffer)) => Ok(Self {
                bo,
                buffer,
                busy: false,
                last_frame_id: 0,
            }),
            Ok(None) => bail!("compositor did not return created/failed for dmabuf params"),
            Err(msg) => bail!("compositor rejected dmabuf import: {msg}"),
        }
    }

    fn destroy(self) {
        self.buffer.destroy();
    }
}

enum SwapchainKind {
    Shm(Vec<ShmSlot>),
    Dmabuf(Vec<DmabufSlot>),
}

/// Triple-buffered swapchain supporting live switching across DMABUF XR24, DMABUF AR24, and wl_shm.
pub struct Swapchain {
    width: u32,
    height: u32,
    modifier: Option<u64>,
    kind: SwapchainKind,
}

impl Swapchain {
    pub fn create_shm(
        shm: &WlShm,
        qh: &QueueHandle<WaylandState>,
        width: u32,
        height: u32,
        generation: u64,
    ) -> Result<Self> {
        let mut slots = Vec::with_capacity(SWAPCHAIN_SLOTS);
        for idx in 0..SWAPCHAIN_SLOTS {
            match ShmSlot::create(shm, qh, width, height, generation, idx) {
                Ok(slot) => slots.push(slot),
                Err(err) => {
                    for s in slots {
                        s.destroy();
                    }
                    return Err(err);
                }
            }
        }
        Ok(Self {
            width,
            height,
            modifier: None,
            kind: SwapchainKind::Shm(slots),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_dmabuf(
        mode: BufferMode,
        dmabuf: &ZwpLinuxDmabufV1,
        gbm: &GbmDevice,
        allowed_modifiers: &[u64],
        width: u32,
        height: u32,
        generation: u64,
        state: &mut WaylandState,
        event_queue: &mut EventQueue<WaylandState>,
    ) -> Result<Self> {
        let fourcc = mode
            .drm_fourcc()
            .context("create_dmabuf called for non-DMABUF mode")?;
        let mut slots = Vec::with_capacity(SWAPCHAIN_SLOTS);
        for idx in 0..SWAPCHAIN_SLOTS {
            match DmabufSlot::create(
                dmabuf,
                gbm,
                allowed_modifiers,
                fourcc,
                width,
                height,
                generation,
                idx,
                state,
                event_queue,
            ) {
                Ok(slot) => slots.push(slot),
                Err(err) => {
                    for s in slots {
                        s.destroy();
                    }
                    return Err(err);
                }
            }
        }
        let modifier = slots.first().map(|s| s.bo.modifier());
        Ok(Self {
            width,
            height,
            modifier,
            kind: SwapchainKind::Dmabuf(slots),
        })
    }

    pub fn slot_count(&self) -> usize {
        match &self.kind {
            SwapchainKind::Shm(s) => s.len(),
            SwapchainKind::Dmabuf(s) => s.len(),
        }
    }

    pub fn modifier_hex(&self) -> String {
        match self.modifier {
            Some(m) => format!("0x{m:x}"),
            None => "shm".to_string(),
        }
    }

    /// Acquire a free (non-busy) buffer slot index.
    pub fn acquire_free_slot(&self) -> Option<usize> {
        match &self.kind {
            SwapchainKind::Shm(slots) => slots.iter().position(|s| !s.busy),
            SwapchainKind::Dmabuf(slots) => slots.iter().position(|s| !s.busy),
        }
    }

    pub fn slot_last_frame(&self, slot_idx: usize) -> u64 {
        match &self.kind {
            SwapchainKind::Shm(slots) => slots.get(slot_idx).map_or(0, |s| s.last_frame_id),
            SwapchainKind::Dmabuf(slots) => slots.get(slot_idx).map_or(0, |s| s.last_frame_id),
        }
    }

    pub fn mark_released(&mut self, buffer_id: &ObjectId) {
        match &mut self.kind {
            SwapchainKind::Shm(slots) => {
                for slot in slots {
                    if slot.buffer.id() == *buffer_id {
                        slot.busy = false;
                        break;
                    }
                }
            }
            SwapchainKind::Dmabuf(slots) => {
                for slot in slots {
                    if slot.buffer.id() == *buffer_id {
                        slot.busy = false;
                        break;
                    }
                }
            }
        }
    }

    /// Upload dirty rectangles from `shadow_buf` into `slot_idx`, mark it busy, and return `&WlBuffer`.
    pub fn upload_and_commit_prepare(
        &mut self,
        slot_idx: usize,
        shadow_buf: &[u32],
        rects_to_upload: &[Rect],
        frame_seq: u64,
    ) -> Result<&WlBuffer> {
        match &mut self.kind {
            SwapchainKind::Shm(slots) => {
                let slot = slots.get_mut(slot_idx).context("invalid shm slot index")?;
                slot.upload_rects(shadow_buf, self.width, self.height, rects_to_upload);
                slot.busy = true;
                slot.last_frame_id = frame_seq;
                Ok(&slot.buffer)
            }
            SwapchainKind::Dmabuf(slots) => {
                let slot = slots
                    .get_mut(slot_idx)
                    .context("invalid dmabuf slot index")?;
                slot.bo
                    .upload_rects(shadow_buf, self.width, self.height, rects_to_upload)?;
                slot.busy = true;
                slot.last_frame_id = frame_seq;
                Ok(&slot.buffer)
            }
        }
    }

    pub fn destroy(self, _conn: &Connection) {
        match self.kind {
            SwapchainKind::Shm(slots) => {
                for s in slots {
                    s.destroy();
                }
            }
            SwapchainKind::Dmabuf(slots) => {
                for s in slots {
                    s.destroy();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_history_tracks_union_across_triple_buffer_slots() {
        let mut hist = DirtyHistory::new();
        let full = Rect::new(0, 0, 800, 600);

        hist.record(1, vec![full]);
        hist.record(2, vec![Rect::new(0, 300, 800, 80)]);
        hist.record(3, vec![Rect::new(10, 10, 100, 40)]);
        hist.record(4, vec![Rect::new(0, 300, 800, 80)]);

        // A slot never written before gets full frame.
        assert_eq!(hist.rects_since(0, 4, full), vec![full]);

        // A slot written on frame 1 needs frames 2, 3, 4.
        let rects = hist.rects_since(1, 4, full);
        assert_eq!(rects.len(), 3);

        // If frame 1 evicted from history, falls back safely to full.
        for seq in 5..=25 {
            hist.record(seq, vec![Rect::new(0, 300, 800, 80)]);
        }
        assert_eq!(hist.rects_since(2, 25, full), vec![full]);
    }
}
